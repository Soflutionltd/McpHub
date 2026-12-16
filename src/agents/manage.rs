//! Ce que le tableau de bord lit et demande : l'état du dossier des agents, le contenu d'un
//! élément, et les variantes `--json` des commandes `McpHub agents ...`.
//!
//! Deux moitiés, pour deux appelants :
//!
//! - les lectures ([`status`], [`item`]) ne font que lire des fichiers : le démon les appelle
//!   dans son propre processus ;
//! - les écritures ([`run_json`]) lancent `git` et `claude` : elles ne tournent que dans un
//!   processus `McpHub agents <commande> --json`, que le démon lance et dont il lit la sortie.
//!   Une commande `--json` écrit un seul document JSON sur sa sortie standard ; en cas de
//!   refus, `{"error": ..., "code": ...}` et un code de sortie non nul.

use super::enforced_codex::Setting;
use super::plugins::{self, files, UNDONE_PREFIX};
use super::{
    auto_update, catalog, cost, coverage, enforced, enforced_codex, skills, subagents, sync, vendor,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Taille maximale du diff rendu pour une relecture, en octets. Le diff complet reste dans
/// `.updates/<nom>.diff`.
pub const DIFF_LIMIT_BYTES: usize = 64 * 1024;
/// Lignes d'erreur du journal de synchronisation rendues par [`status`].
const SYNC_ERRORS_SHOWN: usize = 5;
const MAX_NAME_CHARS: usize = 128;
const BACKUPS_DIR: &str = ".backups";
/// Fichiers qu'un agent ne fait que lire ; tout autre fichier d'un skill est à lire avant de
/// l'installer (script ou binaire).
const TEXT_EXTENSIONS: [&str; 7] = ["md", "txt", "json", "yaml", "yml", "toml", "csv"];

/// Un refus, avec le code HTTP que le tableau de bord rend.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
}

fn refuse(status: u16, message: impl Into<String>) -> Refusal {
    Refusal {
        status,
        message: message.into(),
    }
}

/// Les deux genres d'éléments de tiers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Skill,
    Plugin,
}

impl Kind {
    pub fn parse(text: &str) -> Option<Kind> {
        match text {
            "skill" => Some(Kind::Skill),
            "plugin" => Some(Kind::Plugin),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Skill => "skill",
            Kind::Plugin => "plugin",
        }
    }

    /// `vendor/` ou `plugins/`.
    fn root(self, agents: &Path) -> PathBuf {
        agents.join(match self {
            Kind::Skill => "vendor",
            Kind::Plugin => "plugins",
        })
    }

    fn source_file(self) -> &'static str {
        match self {
            Kind::Skill => vendor::SOURCE_FILE,
            Kind::Plugin => plugins::SOURCE_FILE,
        }
    }

    /// Dépôt et commit du fichier source de `dir`.
    fn source(self, dir: &Path) -> Option<(String, String, Option<String>)> {
        match self {
            Kind::Skill => vendor::read_source(dir).map(|s| (s.repo, s.commit, s.branch)),
            Kind::Plugin => plugins::read_source(dir).map(|s| (s.repo, s.commit, s.branch)),
        }
    }
}

// ─── Noms et chemins reçus de l'extérieur ────────────────────────────────

/// Un nom d'élément est un seul nom de dossier (`<plugin>:<skill>` pour un skill de plugin) :
/// jamais un chemin.
pub fn valid_item_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && !name.starts_with(['.', '-'])
        && !name.contains("..")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

/// Un fichier demandé est un chemin relatif fait de noms seulement : ni `..`, ni racine.
pub fn valid_relative_file(file: &str) -> bool {
    let path = Path::new(file);
    !file.is_empty()
        && file.len() <= 512
        && !file.chars().any(|c| c.is_control() || c == '\\')
        && !path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
}

fn folder_name(dir: &Path) -> String {
    dir.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

/// Le plugin rangé sous le dossier `name`, à défaut celui que son manifeste nomme ainsi.
fn find_plugin(root: &Path, name: &str) -> Option<plugins::Plugin> {
    let all = plugins::list(root);
    all.iter()
        .find(|plugin| folder_name(&plugin.dir) == name)
        .or_else(|| all.iter().find(|plugin| plugin.name == name))
        .cloned()
}

// ─── Relecture d'une copie préparée ──────────────────────────────────────

fn has_backup(root: &Path, name: &str) -> bool {
    std::fs::read_dir(root.join(BACKUPS_DIR).join(name))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            entry.path().is_dir()
                && !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(UNDONE_PREFIX)
        })
}

fn is_text(relative: &Path) -> bool {
    relative
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| TEXT_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Fichiers qui diffèrent entre la copie rangée (`old`, absente pour un nouvel élément) et la
/// copie préparée : chemin, ce qui change, taille, et si c'est du texte à lire seulement.
fn changed_files(old: Option<&Path>, new: &Path, skip: &[&str]) -> Vec<Value> {
    let before = old.map(|dir| files(dir, skip)).unwrap_or_default();
    let after = files(new, skip);
    let mut all: Vec<&PathBuf> = before.iter().chain(&after).collect();
    all.sort();
    all.dedup();
    all.into_iter()
        .filter_map(|relative| {
            let stored = old.filter(|_| before.contains(relative));
            let change = match (stored, after.contains(relative)) {
                (None, true) => "added",
                (Some(_), false) => "removed",
                (Some(dir), true) => {
                    if std::fs::read(dir.join(relative)).ok()
                        == std::fs::read(new.join(relative)).ok()
                    {
                        return None;
                    }
                    "modified"
                }
                (None, false) => return None,
            };
            let on_disk = if change == "removed" {
                stored.map(|dir| dir.join(relative))
            } else {
                Some(new.join(relative))
            };
            let size = on_disk
                .and_then(|path| std::fs::metadata(path).ok())
                .map(|meta| meta.len());
            Some(json!({
                "path": relative.to_string_lossy(),
                "change": change,
                "size": size,
                "text": is_text(relative),
            }))
        })
        .collect()
}

/// Diff unifié entre deux dossiers de `root`, chemins relatifs à `root` (`git diff
/// --no-index` sort avec le code 1 quand ils diffèrent, ce qui n'est pas une erreur ici).
fn unified_diff(root: &Path, old: &Path, new: &Path) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .args(["diff", "--no-index", "--no-color", "--no-ext-diff", "--"])
        .arg(old)
        .arg(new)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git diff: {}", e))?;
    match out.status.code() {
        Some(0) | Some(1) => Ok(String::from_utf8_lossy(&out.stdout).to_string()),
        _ => Err(format!(
            "git diff: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

fn diff_file(root: &Path, name: &str) -> PathBuf {
    root.join(vendor::UPDATES_DIR)
        .join(format!("{}.diff", name))
}

/// Écrit `.updates/<nom>.diff` : le diff de la copie rangée vers la copie préparée, ou tout
/// le contenu de la copie préparée quand rien n'est encore rangé.
fn write_diff(root: &Path, name: &str) -> Result<(), String> {
    let staged = Path::new(vendor::UPDATES_DIR).join(name);
    let stored = root.join(name);
    let diff = if stored.exists() {
        unified_diff(root, Path::new(name), &staged)?
    } else {
        let empty = Path::new(vendor::UPDATES_DIR).join(format!(".empty-{}", std::process::id()));
        std::fs::create_dir_all(root.join(&empty)).map_err(|e| e.to_string())?;
        let diff = unified_diff(root, &empty, &staged);
        let _ = std::fs::remove_dir(root.join(&empty));
        diff?
    };
    let path = diff_file(root, name);
    std::fs::write(&path, diff).map_err(|e| format!("{}: {}", path.display(), e))
}

/// Coupe `text` à `limit` octets au plus, sur une frontière de caractère.
fn truncate_bytes(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// La copie préparée de `name` dans `.updates/`, pour qui va la relire : d'où elle vient, ce
/// qu'elle change, et le diff écrit au moment où elle a été préparée (coupé à
/// `DIFF_LIMIT_BYTES`). `None` quand rien n'est préparé.
pub fn review(kind: Kind, agents: &Path, name: &str) -> Option<Value> {
    let root = kind.root(agents);
    let staged = root.join(vendor::UPDATES_DIR).join(name);
    let (repo, to_commit, _) = kind.source(&staged)?;
    let stored = root.join(name);
    let from_commit = kind.source(&stored).map(|(_, commit, _)| commit);
    let diff = std::fs::read_to_string(diff_file(&root, name)).ok();
    let shown = diff
        .as_deref()
        .map(|text| truncate_bytes(text, DIFF_LIMIT_BYTES));
    Some(json!({
        "kind": kind.label(),
        "name": name,
        "repo": catalog::without_userinfo(&repo),
        "from_commit": from_commit,
        "to_commit": to_commit,
        "new": !stored.exists(),
        "files": changed_files(
            stored.exists().then_some(stored.as_path()),
            &staged,
            &[kind.source_file()],
        ),
        "diff": shown,
        "diff_bytes": diff.as_ref().map(String::len),
        "diff_truncated": diff.as_ref().is_some_and(|text| text.len() > DIFF_LIMIT_BYTES),
        "diff_limit_bytes": DIFF_LIMIT_BYTES,
    }))
}

// ─── Lectures, pour le démon ─────────────────────────────────────────────

/// Skills et plugins de tiers rangés : d'où ils viennent, si une mise à jour préparée attend
/// d'être relue, et si une copie précédente peut être remise.
fn third_party(agents: &Path, updates: &auto_update::Settings) -> Vec<Value> {
    let entry = |kind: Kind, name: &str, title: &str, dir: &Path| -> Option<Value> {
        let (repo, commit, branch) = kind.source(dir)?;
        let root = kind.root(agents);
        let staged = kind
            .source(&root.join(vendor::UPDATES_DIR).join(name))
            .map(|(_, staged_commit, _)| staged_commit)
            .filter(|staged_commit| *staged_commit != commit);
        Some(json!({
            "kind": kind.label(),
            "name": name,
            "title": title,
            "repo": catalog::without_userinfo(&repo),
            "commit": commit,
            "branch": branch,
            "update_ready": staged.is_some(),
            "staged_commit": staged,
            "has_backup": has_backup(&root, name),
            // La confiance vaut pour l'origine à laquelle elle a été donnée, pas pour le nom.
            "trusted": updates.trusts(
                &format!("{}:{}", kind.label(), name),
                match kind {
                    Kind::Skill => auto_update::skill_origin(dir),
                    Kind::Plugin => auto_update::plugin_origin(dir),
                }
                .as_ref(),
            ),
        }))
    };
    let vendor_root = Kind::Skill.root(agents);
    let mut names: Vec<String> = std::fs::read_dir(&vendor_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && vendor_root.join(name).join("SKILL.md").is_file())
        .collect();
    names.sort();
    let mut out: Vec<Value> = names
        .iter()
        .filter_map(|name| entry(Kind::Skill, name, name, &vendor_root.join(name)))
        .collect();
    out.extend(
        plugins::list(&Kind::Plugin.root(agents))
            .iter()
            .filter_map(|plugin| {
                entry(
                    Kind::Plugin,
                    &folder_name(&plugin.dir),
                    &plugin.name,
                    &plugin.dir,
                )
            }),
    );
    out
}

/// Report declarations only. Never return commands, matchers or arguments.
/// A declaration does not imply client approval or successful execution.
fn hook_summary(path: &Path) -> Option<Value> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(json!({"unreadable":true})),
    };
    let Ok(data) = serde_json::from_reader::<_, Value>(file.take(256 * 1024)) else {
        return Some(json!({"unreadable":true}));
    };
    let Some(events) = data["hooks"].as_object() else {
        return Some(json!({"unreadable":true}));
    };
    let mut before = 0;
    let mut other = 0;
    for (event, entries) in events {
        let Some(rows) = entries.as_array() else {
            return Some(json!({"unreadable":true}));
        };
        let count: usize = rows
            .iter()
            .map(|r| r["hooks"].as_array().map_or(1, Vec::len))
            .sum();
        if event.eq_ignore_ascii_case("PreToolUse") {
            before += count
        } else {
            other += count
        }
    }
    Some(json!({"before":before,"other":other}))
}

fn hook_inventory(agents: &Path) -> Vec<Value> {
    let mut result = Vec::new();
    for plugin in plugins::list(&agents.join("plugins")) {
        for (variant, path) in [
            ("plugin", plugin.dir.join("hooks/hooks.json")),
            ("cursor", plugin.dir.join("cursor/hooks.json")),
        ] {
            if let Some(summary) = hook_summary(&path) {
                result.push(json!({"plugin":plugin.name,"variant":variant,"summary":summary}));
            }
        }
    }
    result
}

#[cfg(test)]
#[test]
fn hook_counts_are_redacted() {
    let path = std::env::temp_dir().join(format!("mcphub-hooks-{}.json", std::process::id()));
    std::fs::write(
        &path,
        r#"{"hooks":{"PreToolUse":[{"hooks":[{"command":"private"},{}]}],"Stop":[{}]}}"#,
    )
    .unwrap();
    assert_eq!(hook_summary(&path), Some(json!({"before":2,"other":1})));
    std::fs::write(&path, "{").unwrap();
    assert_eq!(hook_summary(&path), Some(json!({"unreadable":true})));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(hook_summary(&path), None);
}

/// L'état du dossier des agents : outils connus (branchés ou non, détectés ou non), réglages et état des mises à jour
/// automatiques, dernier compte rendu, éléments de tiers, dernières erreurs de
/// synchronisation. Ne fait que lire.
pub fn status() -> Result<Value, String> {
    let agents = super::agents_dir().ok_or("Cannot find home directory")?;
    let (set_up, tools, manifest_error) = match sync::tools_state() {
        Ok((set_up, tools)) => (set_up, tools, None),
        Err(error) => (true, Vec::new(), Some(error)),
    };
    let updates = auto_update::status();
    let delay_secs = updates.delay_days * 24 * 3600;
    let listed = |keep: fn(&auto_update::ItemStatus) -> bool| -> Vec<Value> {
        updates
            .items
            .iter()
            .filter(|item| keep(item))
            .map(|item| {
                json!({
                    "kind": item.kind,
                    "name": item.name,
                    "waiting_since": item.waiting_since,
                    "installs_after": item.waiting_since.map(|since| since + delay_secs),
                    "reason": item.held,
                })
            })
            .collect()
    };
    let report = auto_update::pending_report().map(|(updated, held)| {
        json!({
            "updated": updated,
            "held": held
                .into_iter()
                .map(|(name, reason)| json!({"name": name, "reason": reason}))
                .collect::<Vec<_>>(),
        })
    });
    Ok(json!({
        "hook_inventory":hook_inventory(&agents),
        "agents_dir": agents.display().to_string(),
        "exists": agents.is_dir(),
        "set_up": set_up,
        "manifest_error": manifest_error,
        "tools": tools
            .iter()
            .map(|tool| json!({
                "id": tool.id,
                "name": tool.name,
                "wired": tool.wired,
                "detected": tool.detected,
                // Par type de contenu : ce que McpHub a écrit et ce que l'outil dit en lire.
                "contents": tool
                    .contents
                    .iter()
                    .map(|content| json!({
                        "kind": content.kind,
                        "state": content.state.id(),
                        "location": content.location,
                        "detail": content.detail,
                        "action": content.action,
                        "source": content.source,
                    }))
                    .collect::<Vec<_>>(),
                "needs_attention": tool
                    .contents
                    .iter()
                    .filter(|content| content.needs_attention())
                    .count(),
            }))
            .collect::<Vec<_>>(),
        "session_note": coverage::SESSION_NOTE,
        "on_demand_note": coverage::ON_DEMAND_NOTE,
        "auto_update": {
            "auto": updates.auto,
            "auto_forced": auto_update::auto_forced(),
            "delay_days": updates.delay_days,
            "max_delay_days": auto_update::MAX_DELAY_DAYS,
            "trusted": updates.trusted,
            "last_run": updates.last_run,
        },
        "updates": {
            "waiting": listed(|item| item.waiting_since.is_some() && item.held.is_none()),
            "held": listed(|item| item.held.is_some()),
            "rejected": listed(|item| item.rejected),
        },
        "last_report": report,
        "third_party": third_party(&agents, &auto_update::settings()),
        "sync_errors": sync::recent_errors(SYNC_ERRORS_SHOWN),
        "sync_health": sync::sync_health(),
        "enforced": enforced_value()?,
        "cost": cost::value(&agents, dirs::home_dir().as_deref()),
        "external_subagents": dirs::home_dir()
            .map(|home| {
                let claude = std::env::var("CLAUDE_CONFIG_DIR")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".claude"));
                subagents::external(&agents, &home, &claude)
                    .into_iter()
                    .map(|ext| ext.subagent.name)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
    }))
}

/// Les réglages imposés aux clients : une section par client, et pour chaque règle où elle
/// en est dans le fichier de réglages du client.
fn enforced_value() -> Result<Value, String> {
    let state = sync::enforced_state()?;
    Ok(json!({
        "source": state.source,
        "source_error": state.source_error,
        "available": state.available,
        "clients": [{
            "id": "claude",
            "name": "Claude Code",
            "wired": state.wired,
            "file": state.file,
            "error": state.file_error,
            "deny": state
                .deny
                .iter()
                .map(|rule| json!({
                    "rule": rule.rule,
                    "state": rule.state,
                    "detail": rule.detail,
                }))
                .collect::<Vec<_>>(),
        }, {
            "id": "codex",
            "name": "Codex",
            "wired": state.codex.wired,
            "file": state.codex.file,
            "error": state.codex.file_error,
            "settings": state.codex.settings.iter().map(codex_row).collect::<Vec<_>>(),
        }],
    }))
}

/// Un réglage imposé à Codex : sa forme (`form`, et `server`, `tool` ou `plugin`), son nom
/// dans un message et où il en est.
fn codex_row(row: &sync::CodexRow) -> Value {
    let mut value = json!(row.setting);
    value["label"] = json!(row.setting.label());
    value["state"] = json!(row.state);
    value["detail"] = json!(row.detail);
    value
}

/// Lit un fichier texte sous `base` sans en sortir par un lien symbolique, dans la limite de
/// taille d'une lecture de skill.
fn read_inside(base: &Path, path: &Path, label: &str) -> Result<String, Refusal> {
    let root = base
        .canonicalize()
        .map_err(|_| refuse(404, format!("{} does not exist", base.display())))?;
    let resolved = path
        .canonicalize()
        .map_err(|_| refuse(404, format!("{} does not exist", label)))?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return Err(refuse(
            400,
            format!("{} is not a file inside {}", label, base.display()),
        ));
    }
    let size = resolved.metadata().map(|meta| meta.len()).unwrap_or(0);
    if size > skills::MAX_FILE_BYTES {
        return Err(refuse(
            413,
            format!(
                "{} is {} KB, above the {} KB limit of one read",
                label,
                size / 1024,
                skills::MAX_FILE_BYTES / 1024
            ),
        ));
    }
    std::fs::read_to_string(&resolved)
        .map_err(|_| refuse(415, format!("{} is not a text file", label)))
}

/// Refus de `skills::read_skill_file`, avec le code qui lui correspond.
fn file_refusal(message: String) -> Refusal {
    let status = if message.starts_with("No file ") {
        404
    } else if message.contains("KB limit") {
        413
    } else if message.ends_with("is not a text file.") {
        415
    } else {
        400
    };
    refuse(status, message)
}

/// Le contenu d'un skill rangé dans un dossier quelconque (`dir`) : son `SKILL.md` et la
/// liste de ses autres fichiers, ou un de ces fichiers. Mêmes gardes que pour un skill du
/// dossier des agents.
pub fn skill_at(
    dir: &Path,
    name: &str,
    origin: &str,
    file: Option<&str>,
) -> Result<Value, Refusal> {
    match file {
        Some(file) => {
            if !valid_relative_file(file) {
                return Err(refuse(
                    400,
                    "file must be a relative path inside the skill folder, without '..'",
                ));
            }
            Ok(json!({
                "type": "skill",
                "name": name,
                "file": file,
                "content": skills::read_skill_file(dir, file).map_err(file_refusal)?,
            }))
        }
        None => Ok(json!({
            "type": "skill",
            "name": name,
            "origin": origin,
            "dir": dir.display().to_string(),
            "file": "SKILL.md",
            "content": skills::read_skill_file(dir, "SKILL.md").map_err(file_refusal)?,
            "files": skills::skill_files(dir),
        })),
    }
}

fn skill_item(agents: &Path, name: &str, file: Option<&str>) -> Result<Value, Refusal> {
    let all = skills::list(agents);
    let skill = skills::find(&all, name).map_err(|message| refuse(404, message))?;
    let mut item = skill_at(&skill.dir, &skill.name, &skill.origin, file)?;
    if file.is_none() && skill.origin == "vendor" {
        let folder = folder_name(&skill.dir);
        let source = vendor::read_source(&skill.dir);
        item["source"] = json!(source.map(|source| json!({
            "repo": catalog::without_userinfo(&source.repo),
            "commit": source.commit,
            "branch": source.branch,
            "path": source.path,
        })));
        item["update"] = json!(review(Kind::Skill, agents, &folder));
        item["has_backup"] = json!(has_backup(&Kind::Skill.root(agents), &folder));
    }
    Ok(item)
}

fn rule_item(agents: &Path, name: &str) -> Result<Value, Refusal> {
    if name != "AGENTS.md" {
        return Err(refuse(404, format!("No rules file named '{}'.", name)));
    }
    let path = agents.join("rules").join("AGENTS.md");
    Ok(json!({
        "type": "rule",
        "name": name,
        "path": path.display().to_string(),
        "content": read_inside(agents, &path, "rules/AGENTS.md")?,
    }))
}

fn plugin_item(agents: &Path, name: &str) -> Result<Value, Refusal> {
    let root = Kind::Plugin.root(agents);
    let plugin = find_plugin(&root, name)
        .ok_or_else(|| refuse(404, format!("No plugin named '{}'.", name)))?;
    let folder = folder_name(&plugin.dir);
    let manifest = read_inside(
        &root,
        &plugin.dir.join(".claude-plugin").join("plugin.json"),
        ".claude-plugin/plugin.json",
    )?;
    let prefix = format!("plugin:{}", folder);
    let plugin_skills: Vec<Value> = skills::list(agents)
        .into_iter()
        .filter(|skill| skill.origin == prefix)
        .map(|skill| json!({"name": skill.name, "description": skill.description}))
        .collect();
    let source = plugins::read_source(&plugin.dir);
    Ok(json!({
        "type": "plugin",
        "name": folder,
        "title": plugin.name,
        "version": plugin.version,
        "description": plugin.description,
        "dir": plugin.dir.display().to_string(),
        "cursor_variant": plugin.cursor_dir.is_some(),
        "manifest": manifest,
        "source": source.map(|source| json!({
            "repo": catalog::without_userinfo(&source.repo),
            "commit": source.commit,
            "branch": source.branch,
            "claude": source.claude,
            "cursor": source.cursor,
        })),
        "skills": plugin_skills,
        "update": review(Kind::Plugin, agents, &folder),
        "has_backup": has_backup(&root, &folder),
    }))
}

fn subagent_item(agents: &Path, name: &str) -> Result<Value, Refusal> {
    if let Some(sub) = subagents::find(agents, name) {
        return Ok(json!({
            "type": "subagent",
            "name": sub.name,
            "file": sub.file_name,
            "origin": "perso",
            "description": sub.description,
            "model": sub.model,
            "claude_model": sub.claude_model,
            "readonly": sub.readonly,
            "is_background": sub.is_background,
            "path": sub.path.display().to_string(),
            "content": sub.raw,
            "rendered_claude": subagents::render_for_tool(&sub, "claude"),
            "rendered_cursor": subagents::render_for_tool(&sub, "cursor"),
        }));
    }
    if let Some(home) = dirs::home_dir() {
        let claude = std::env::var("CLAUDE_CONFIG_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        if let Some(ext) = subagents::external(agents, &home, &claude)
            .into_iter()
            .find(|e| e.subagent.name == name)
        {
            let sub = ext.subagent;
            return Ok(json!({
                "type": "subagent",
                "name": sub.name,
                "file": sub.file_name,
                "origin": "external",
                "description": sub.description,
                "model": sub.model,
                "claude_model": sub.claude_model,
                "readonly": sub.readonly,
                "is_background": sub.is_background,
                "path": sub.path.display().to_string(),
                "content": sub.raw,
                "rendered_claude": subagents::render_for_tool(&sub, "claude"),
                "rendered_cursor": subagents::render_for_tool(&sub, "cursor"),
            }));
        }
    }
    Err(refuse(404, format!("No subagent named '{}'.", name)))
}

/// Le contenu lisible d'un élément : `kind` vaut `skill`, `rule`, `subagent` ou `plugin`. `file`
/// ne vaut que pour un skill (un autre fichier de son dossier). Ne fait que lire.
pub fn item(kind: &str, name: &str, file: Option<&str>) -> Result<Value, Refusal> {
    if !matches!(kind, "skill" | "rule" | "subagent" | "plugin") {
        return Err(refuse(400, "type must be skill, rule, subagent or plugin"));
    }
    if !valid_item_name(name) {
        return Err(refuse(400, "name must be the name of one item, not a path"));
    }
    if file.is_some() && kind != "skill" {
        return Err(refuse(400, "file is only read for a skill"));
    }
    if file.is_some_and(|file| !valid_relative_file(file)) {
        return Err(refuse(
            400,
            "file must be a relative path inside the skill folder, without '..'",
        ));
    }
    let agents = super::agents_dir().ok_or_else(|| refuse(500, "Cannot find home directory"))?;
    match kind {
        "skill" => skill_item(&agents, name, file),
        "rule" => rule_item(&agents, name),
        "subagent" => subagent_item(&agents, name),
        _ => plugin_item(&agents, name),
    }
}

// ─── Commandes `--json`, pour le processus enfant ────────────────────────

type Answer = (i32, Value);

fn fail(code: &str, message: impl Into<String>) -> Answer {
    (1, json!({"error": message.into(), "code": code}))
}

fn sync_value(outcome: &sync::SyncOutcome) -> Value {
    json!({
        "ok": outcome.errors.is_empty(),
        "catalog_updated": outcome.catalog_updated,
        "done": outcome.done,
        "skipped": outcome.skipped,
        "errors": outcome.errors,
    })
}

fn sync_json() -> Answer {
    let outcome = sync::sync_now();
    if !outcome.set_up && outcome.errors.is_empty() {
        return fail(
            "not_set_up",
            "No tool is wired yet: run McpHub agents setup first.",
        );
    }
    (0, sync_value(&outcome))
}

/// Le document d'un branchement ou d'un débranchement.
fn wiring_value(outcome: &sync::WiringOutcome) -> Value {
    json!({
        "ok": outcome.errors.is_empty(),
        "dry_run": outcome.dry_run,
        "tools": outcome.tools,
        "done": outcome.done,
        "skipped": outcome.skipped,
        "errors": outcome.errors,
    })
}

fn wiring_refusal(refused: sync::WiringRefusal) -> Answer {
    // 2 : la ligne de commande elle-même est refusée (outil inconnu).
    fail(
        if refused.exit == 2 {
            "invalid"
        } else {
            "failed"
        },
        refused.message,
    )
}

/// `agents setup [--tools a,b] [--dry-run]` : crée le dossier s'il manque et branche les
/// outils. Une erreur sur un outil n'arrête pas les autres : elle est dans `errors`.
fn setup_json(args: &[String]) -> Answer {
    match sync::setup_now(args) {
        Ok(outcome) => {
            let mut answer = wiring_value(&outcome);
            answer["created"] = json!(outcome.created);
            (0, answer)
        }
        Err(refused) => wiring_refusal(refused),
    }
}

/// `agents uninstall [--tools a,b] [--dry-run]` : débranche, puis synchronise pour que les
/// outils restants et le catalogue suivent aussitôt (`sync` est absent d'un essai à blanc et
/// quand plus rien n'est branché nulle part).
fn uninstall_json(args: &[String]) -> Answer {
    match sync::uninstall_now(args) {
        Ok(outcome) => {
            let mut answer = wiring_value(&outcome);
            answer["removed"] = json!(outcome.removed);
            if !outcome.dry_run && sync::is_set_up() {
                answer["sync"] = sync_value(&sync::sync_now());
            }
            (0, answer)
        }
        Err(refused) => wiring_refusal(refused),
    }
}

fn agents_root() -> Result<PathBuf, Answer> {
    let agents = super::agents_dir().ok_or_else(|| fail("failed", "Cannot find home directory"))?;
    if !agents.is_dir() {
        return Err(fail(
            "not_set_up",
            format!(
                "{} does not exist: run McpHub agents setup first.",
                agents.display()
            ),
        ));
    }
    Ok(agents)
}

/// Le premier argument qui n'est ni une option ni la valeur d'une option.
fn positional<'a>(args: &'a [String], valued: &[&str]) -> Option<&'a str> {
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
        } else if valued.contains(&arg.as_str()) {
            skip = true;
        } else if !arg.starts_with("--") {
            return Some(arg);
        }
    }
    None
}

/// Prépare la tête amont d'un skill de tiers et dit où il en est.
fn check_skill(agents: &Path, name: &str) -> Value {
    let root = Kind::Skill.root(agents);
    let stored = root.join(name);
    let Some(source) = vendor::read_source(&stored) else {
        return json!({"kind": "skill", "name": name, "status": "manual"});
    };
    let path = (source.path != ".").then_some(source.path.as_str());
    let staged = match vendor::stage(
        &root,
        &source.repo,
        source.branch.as_deref(),
        Some(name),
        path,
    ) {
        Ok(staged) => staged,
        Err(vendor::StageError::Choose(_)) => {
            return json!({
                "kind": "skill", "name": name, "status": "error",
                "error": "its repository now holds several skills at its root: add it again from its repository",
            })
        }
        Err(vendor::StageError::Other(error)) => {
            return json!({"kind": "skill", "name": name, "status": "error", "error": error})
        }
    };
    if vendor::same_content(&stored, &staged.dir) {
        let _ = std::fs::remove_dir_all(&staged.dir);
        return json!({
            "kind": "skill", "name": name, "status": "up_to_date", "commit": staged.source.commit,
        });
    }
    if let Err(error) = write_diff(&root, name) {
        return json!({"kind": "skill", "name": name, "status": "error", "error": error});
    }
    json!({
        "kind": "skill", "name": name, "status": "update",
        "links_left_out": staged.links.iter().map(|link| link.to_string_lossy()).collect::<Vec<_>>(),
        "review": review(Kind::Skill, agents, name),
    })
}

/// Prépare la tête amont d'un plugin de tiers et dit où il en est.
fn check_plugin(agents: &Path, plugin: &plugins::Plugin) -> Option<Value> {
    let root = Kind::Plugin.root(agents);
    let folder = folder_name(&plugin.dir);
    let source = plugins::read_source(&plugin.dir)?;
    let base = json!({"kind": "plugin", "name": folder, "title": plugin.name});
    let with = |extra: Value| {
        let mut item = base.clone();
        if let (Some(item), Some(extra)) = (item.as_object_mut(), extra.as_object()) {
            item.extend(extra.clone());
        }
        item
    };
    Some(
        match plugins::stage(&root, plugins::UPDATES_DIR, &folder, &source) {
            Err(error) => with(json!({"status": "error", "error": error})),
            Ok((staged, upstream)) if upstream.commit == source.commit => {
                let _ = std::fs::remove_dir_all(&staged);
                with(json!({"status": "up_to_date", "commit": source.commit}))
            }
            Ok(_) => match write_diff(&root, &folder) {
                Err(error) => with(json!({"status": "error", "error": error})),
                Ok(()) => with(json!({
                    "status": "update",
                    "review": review(Kind::Plugin, agents, &folder),
                })),
            },
        },
    )
}

/// `update-skills [NOM] --json` et `update-plugins [NOM] --json` : prépare sans rien appliquer.
fn check_json(kind: Kind, only: Option<&str>) -> Answer {
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    if only.is_some_and(|name| !valid_item_name(name)) {
        return fail("invalid", "the name must be one folder name");
    }
    let items: Vec<Value> = match kind {
        Kind::Skill => {
            let root = kind.root(&agents);
            let mut names: Vec<String> = std::fs::read_dir(&root)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| !name.starts_with('.') && root.join(name).join("SKILL.md").is_file())
                .filter(|name| only.is_none_or(|wanted| wanted == name))
                .collect();
            names.sort();
            names
                .iter()
                .map(|name| check_skill(&agents, name))
                .collect()
        }
        Kind::Plugin => plugins::list(&kind.root(&agents))
            .iter()
            .filter(|plugin| only.is_none_or(|wanted| wanted == folder_name(&plugin.dir)))
            .filter_map(|plugin| check_plugin(&agents, plugin))
            .collect(),
    };
    if let (Some(name), true) = (only, items.is_empty()) {
        return fail(
            "not_found",
            format!("No third-party {} named '{}'.", kind.label(), name),
        );
    }
    (
        0,
        json!({"items": items, "diff_limit_bytes": DIFF_LIMIT_BYTES}),
    )
}

/// `update-skills NOM --apply --json` et `update-plugins NOM --apply --json` : installe la
/// copie préparée d'un élément déjà rangé, puis synchronise.
fn apply_update_json(kind: Kind, only: Option<&str>) -> Answer {
    let Some(name) = only.filter(|name| valid_item_name(name)) else {
        return fail("invalid", "--apply --json needs the name of one item");
    };
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    let root = kind.root(&agents);
    let missing = || {
        fail(
            "not_found",
            format!("No third-party {} named '{}'.", kind.label(), name),
        )
    };
    let nothing_staged = || {
        fail(
            "nothing_staged",
            format!(
                "Nothing is staged for {}: check for updates first and read what changes.",
                name
            ),
        )
    };
    let (folder, commit, kept) = match kind {
        Kind::Skill => {
            let Some(source) = vendor::read_source(&root.join(name)) else {
                return missing();
            };
            if vendor::read_source(&root.join(vendor::UPDATES_DIR).join(name)).is_none() {
                return nothing_staged();
            }
            match vendor::apply_staged(&root, name, Some(&source.repo)) {
                Ok((applied, kept)) => (name.to_string(), applied.commit, kept),
                Err(error) => return fail("failed", format!("{}: {}", name, error)),
            }
        }
        Kind::Plugin => {
            let Some(plugin) = find_plugin(&root, name)
                .filter(|plugin| plugins::read_source(&plugin.dir).is_some())
            else {
                return missing();
            };
            let folder = folder_name(&plugin.dir);
            let Some(staged) = plugins::read_source(&root.join(plugins::UPDATES_DIR).join(&folder))
            else {
                return nothing_staged();
            };
            match plugins::apply_staged(&root, &folder, &plugin.dir) {
                Ok(kept) => {
                    let _ = std::fs::remove_file(diff_file(&root, &folder));
                    (folder, staged.commit, Some(kept))
                }
                Err(error) => return fail("failed", format!("{}: {}", name, error)),
            }
        }
    };
    let outcome = sync::sync_now();
    (
        0,
        json!({
            "kind": kind.label(),
            "name": folder,
            "commit": commit,
            "backup": kept.map(|kept| kept.display().to_string()),
            "sync": sync_value(&outcome),
        }),
    )
}

/// `add-skill <dépôt> [--skill NOM] [--path DOSSIER] [--branch B] --json` : prépare un skill
/// de tiers dans `vendor/.updates/`, sans rien installer.
fn stage_skill_json(args: &[String]) -> Answer {
    let valued = ["--skill", "--path", "--branch"];
    let Some(spec) = positional(args, &valued) else {
        return fail("invalid", "add-skill needs a repository");
    };
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    let root = Kind::Skill.root(&agents);
    let (repo, from_spec) = match vendor::parse_spec(spec) {
        Ok(parsed) => parsed,
        Err(error) => return fail("invalid", error),
    };
    let skill = vendor::option(args, "--skill")
        .map(String::from)
        .or(from_spec);
    if let Some(name) = skill.as_deref().filter(|name| !vendor::valid_name(name)) {
        return fail(
            "invalid",
            format!("'{}' is not a skill name (letters, digits, - and _)", name),
        );
    }
    let staged = match vendor::stage(
        &root,
        &repo,
        vendor::option(args, "--branch"),
        skill.as_deref(),
        vendor::option(args, "--path"),
    ) {
        Ok(staged) => staged,
        // Pas un refus : le dépôt en contient plusieurs, à l'appelant de dire lequel.
        Err(vendor::StageError::Choose(names)) => {
            return (
                0,
                json!({"status": "choose", "repo": repo, "choose": names}),
            )
        }
        Err(vendor::StageError::Other(error)) => return fail("fetch_failed", error),
    };
    let stored = root.join(&staged.name);
    let installed = stored.exists();
    let base = json!({
        "name": staged.name,
        "repo": staged.source.repo,
        "commit": staged.source.commit,
        "path": staged.source.path,
        "branch": staged.source.branch,
        "installed": installed,
        "hidden_by_own": vendor::own_skill_exists(&root, &staged.name),
        "links_left_out": staged.links.iter().map(|link| link.to_string_lossy()).collect::<Vec<_>>(),
    });
    let with = |extra: Value| {
        let mut answer = base.clone();
        if let (Some(answer), Some(extra)) = (answer.as_object_mut(), extra.as_object()) {
            answer.extend(extra.clone());
        }
        answer
    };
    if installed
        && vendor::read_source(&stored).is_some()
        && vendor::same_content(&stored, &staged.dir)
    {
        let _ = std::fs::remove_dir_all(&staged.dir);
        return (0, with(json!({"status": "up_to_date"})));
    }
    if let Err(error) = write_diff(&root, &staged.name) {
        return fail("failed", error);
    }
    (
        0,
        with(json!({
            "status": "staged",
            "review": review(Kind::Skill, &agents, &staged.name),
        })),
    )
}

/// `add-skill <dépôt> --skill NOM --apply --json` : installe la copie préparée depuis ce
/// dépôt, puis synchronise.
fn apply_skill_json(args: &[String]) -> Answer {
    let valued = ["--skill", "--path", "--branch"];
    let Some(spec) = positional(args, &valued) else {
        return fail("invalid", "add-skill needs a repository");
    };
    let (repo, from_spec) = match vendor::parse_spec(spec) {
        Ok(parsed) => parsed,
        Err(error) => return fail("invalid", error),
    };
    let Some(name) = vendor::option(args, "--skill")
        .map(String::from)
        .or(from_spec)
        .filter(|name| vendor::valid_name(name))
    else {
        return fail("invalid", "--apply needs the skill name (--skill NAME)");
    };
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    let root = Kind::Skill.root(&agents);
    if vendor::own_skill_exists(&root, &name) {
        return fail(
            "conflict",
            format!(
                "{}: a skill of yours has this name in skills/, it would hide the imported one.",
                name
            ),
        );
    }
    let Some(staged) = vendor::read_source(&root.join(vendor::UPDATES_DIR).join(&name)) else {
        return fail(
            "nothing_staged",
            format!("Nothing is staged for {}: fetch it for review first.", name),
        );
    };
    if staged.repo != repo {
        return fail(
            "conflict",
            format!(
                "The copy of {} that was reviewed comes from {}, not from {}: fetch it again from the repository you mean.",
                name,
                catalog::without_userinfo(&staged.repo),
                catalog::without_userinfo(&repo)
            ),
        );
    }
    match vendor::apply_staged(&root, &name, Some(&repo)) {
        Ok((source, kept)) => {
            let outcome = sync::sync_now();
            (
                0,
                json!({
                    "kind": "skill",
                    "name": name,
                    "repo": catalog::without_userinfo(&source.repo),
                    "commit": source.commit,
                    "backup": kept.map(|kept| kept.display().to_string()),
                    "sync": sync_value(&outcome),
                }),
            )
        }
        Err(error) => fail("failed", format!("{}: {}", name, error)),
    }
}

/// `rollback-update NOM --json` : remet la copie précédente, seul sur le verrou des passes.
fn rollback_json(args: &[String]) -> Answer {
    let Some(name) = positional(args, &[]).filter(|name| valid_item_name(name)) else {
        return fail(
            "invalid",
            "rollback-update needs the folder name of one item",
        );
    };
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    let kind = if Kind::Skill
        .root(&agents)
        .join(name)
        .join("SKILL.md")
        .is_file()
    {
        Kind::Skill
    } else if Kind::Plugin.root(&agents).join(name).is_dir() {
        Kind::Plugin
    } else {
        return fail(
            "not_found",
            format!(
                "{}: no third-party skill or plugin folder of that name.",
                name
            ),
        );
    };
    if !has_backup(&kind.root(&agents), name) {
        return fail(
            "no_backup",
            format!("{}: no previous copy is kept, nothing to undo.", name),
        );
    }
    let mut result = None;
    let ran = super::try_alone_on_updates(|| {
        result = Some(auto_update::rollback_update(name));
        0
    });
    match (ran, result) {
        (None, _) => fail(
            "busy",
            "An update run is in progress: try again in a moment.",
        ),
        (Some(_), Some(Ok(()))) => (
            0,
            json!({"kind": kind.label(), "name": name, "restored": true}),
        ),
        (Some(_), Some(Err((_, message)))) => fail("failed", message),
        (Some(_), None) => fail("failed", "the rollback did not run"),
    }
}

/// `agents auto-update --json` : une passe de mise à jour automatique, seule.
fn auto_update_json() -> Answer {
    let mut answer = fail(
        "busy",
        "An update run is in progress: try again in a moment.",
    );
    super::try_alone_on_updates(|| {
        answer = match auto_update::run_pass() {
            Ok(pass) => (
                0,
                json!({
                    "ok": true,
                    "updated": pass.updated,
                    "held": pass
                        .held
                        .iter()
                        .map(|(name, reason)| json!({"name": name, "reason": reason}))
                        .collect::<Vec<_>>(),
                    "waiting": pass.waiting,
                }),
            ),
            Err(error) => fail("not_set_up", error),
        };
        0
    });
    answer
}

/// Le réglage de Codex que nomment les arguments : `server <id>`, `tool <server> <tool>` ou
/// `plugin <name@marketplace>`.
fn codex_setting(args: &[String]) -> Result<Setting, String> {
    let names: Vec<&str> = args.iter().map(|arg| arg.trim()).collect();
    match names.as_slice() {
        ["server", server] => Ok(Setting::Server {
            server: server.to_string(),
        }),
        ["tool", server, tool] => Ok(Setting::Tool {
            server: server.to_string(),
            tool: tool.to_string(),
        }),
        ["plugin", plugin] => Ok(Setting::Plugin {
            plugin: plugin.to_string(),
        }),
        _ => Err(
            "Name what Codex must not use: server <id>, tool <server> <tool> or plugin <name@marketplace>."
                .into(),
        ),
    }
}

/// `agents enforced add-codex | remove-codex ...` : couper un serveur MCP, un outil ou un
/// plugin à Codex, ou cesser de le faire.
fn enforced_codex_json(adding: bool, args: &[String]) -> Answer {
    let setting = match codex_setting(args) {
        Ok(setting) => setting,
        Err(message) => return fail("invalid", message),
    };
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    if let Err((code, message)) = enforced::edit_codex(&agents, &setting, adding) {
        return fail(code, message);
    }
    let outcome = sync::sync_now();
    let state = match sync::enforced_state() {
        Ok(state) => state.codex,
        Err(error) => return fail("failed", error),
    };
    let mut answer = json!({
        "ok": true,
        "setting": setting,
        "label": setting.label(),
        "sync": sync_value(&outcome),
    });
    if adding {
        let found = state.settings.iter().find(|row| row.setting == setting);
        let mut kind = found.map(|row| row.state).unwrap_or("missing");
        let mut detail = found.and_then(|row| row.detail.clone());
        // Refusé par cette synchronisation même : la suivante ne le posera pas davantage.
        if kind == "missing" && detail.as_deref() == Some(sync::NEXT_SYNC) {
            if let Some(error) = outcome.errors.first() {
                kind = "error";
                detail = Some(error.clone());
            }
        }
        answer["state"] = json!(kind);
        answer["detail"] = json!(detail);
    } else {
        // Un réglage adopté, ou que McpHub n'a pas pu défaire, est encore chez le client.
        let left = enforced_codex::read_config(&state.path)
            .ok()
            .flatten()
            .is_some_and(|text| {
                enforced_codex::find(&text, &setting) == Ok(enforced_codex::Found::On)
            });
        answer["left_in_place"] = json!(left);
        answer["file"] = json!(state.file);
    }
    (0, answer)
}

/// `agents enforced [list | add-deny <rule> | remove-deny <rule> | add-codex ... |
/// remove-codex ...]` : les réglages imposés aux clients. Un ajout ou un retrait écrit le
/// fichier source puis synchronise, pour que le fichier de réglages du client suive aussitôt.
fn enforced_json(args: &[String]) -> Answer {
    let command = args.first().map(String::as_str).unwrap_or("list");
    if command == "list" {
        return match enforced_value() {
            Ok(value) => (0, value),
            Err(error) => fail("failed", error),
        };
    }
    if matches!(command, "add-codex" | "remove-codex") {
        return enforced_codex_json(command == "add-codex", &args[1..]);
    }
    if !matches!(command, "add-deny" | "remove-deny") {
        return fail(
            "invalid",
            format!(
                "Unknown command '{}': use list, add-deny <rule>, remove-deny <rule>, add-codex or remove-codex (server <id>, tool <server> <tool>, plugin <name@marketplace>).",
                command
            ),
        );
    }
    let Some(rule) = args.get(1) else {
        return fail("invalid", "A rule is required.");
    };
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    let changed = if command == "add-deny" {
        enforced::add_claude_deny(&agents, rule)
    } else {
        enforced::remove_claude_deny(&agents, rule)
    };
    let rule = match changed {
        Ok(rule) => rule,
        Err((code, message)) => return fail(code, message),
    };
    let outcome = sync::sync_now();
    let state = match sync::enforced_state() {
        Ok(state) => state,
        Err(error) => return fail("failed", error),
    };
    let mut answer = json!({"ok": true, "rule": rule, "sync": sync_value(&outcome)});
    if command == "add-deny" {
        let found = state.deny.iter().find(|known| known.rule == rule);
        let mut kind = found.map(|known| known.state).unwrap_or("missing");
        let mut detail = found.and_then(|known| known.detail.clone());
        // Refusée par cette synchronisation même : la suivante ne la posera pas davantage.
        if kind == "missing" && detail.as_deref() == Some(sync::NEXT_SYNC) {
            if let Some(error) = outcome.errors.first() {
                kind = "error";
                detail = Some(error.clone());
            }
        }
        answer["state"] = json!(kind);
        answer["detail"] = json!(detail);
    } else {
        // Une règle adoptée, ou que McpHub n'a pas pu retirer, est encore chez le client.
        let left = enforced::read_settings(&state.path)
            .ok()
            .flatten()
            .is_some_and(|(_, rules)| rules.contains(&rule));
        answer["left_in_place"] = json!(left);
        answer["file"] = json!(state.file);
    }
    (0, answer)
}

/// `McpHub agents enforced ...` sans `--json` : les mêmes réponses, en texte.
pub fn enforced_cli(args: &[String]) -> i32 {
    let (code, value) = enforced_json(args);
    if let Some(error) = value["error"].as_str() {
        eprintln!("{}", error);
        return if value["code"] == "invalid" { 2 } else { code };
    }
    if let Some(label) = value["label"].as_str() {
        for line in value["sync"]["errors"].as_array().into_iter().flatten() {
            println!("  ✗ {}", line.as_str().unwrap_or_default());
        }
        match value["state"].as_str() {
            Some("applied") => println!("Disabled {} in Codex.", label),
            Some("adopted") => println!(
                "Added {}: it was already disabled in the config of Codex, where it stays as it is.",
                label
            ),
            Some(_) => println!(
                "Added {} to the list, not disabled in Codex yet. {}",
                label,
                value["detail"].as_str().unwrap_or_default()
            ),
            None if value["left_in_place"] == true => println!(
                "Removed {} from the list. It is still disabled in {}: McpHub did not do that, change it by hand if you no longer want it.",
                label,
                value["file"].as_str().unwrap_or_default()
            ),
            None => println!("Removed {} from the list.", label),
        }
        return code;
    }
    if let Some(rule) = value["rule"].as_str() {
        for line in value["sync"]["errors"].as_array().into_iter().flatten() {
            println!("  ✗ {}", line.as_str().unwrap_or_default());
        }
        match value["state"].as_str() {
            Some("applied") => println!("Added \"{}\": Claude Code no longer sees it.", rule),
            Some("adopted") => println!(
                "Added \"{}\": it was already in the settings of Claude Code, where it stays as it is.",
                rule
            ),
            Some(_) => println!(
                "Added \"{}\" to the list, not to Claude Code yet. {}",
                rule,
                value["detail"].as_str().unwrap_or_default()
            ),
            None if value["left_in_place"] == true => println!(
                "Removed \"{}\" from the list. It is still in {}: McpHub did not put it there, remove it by hand if you no longer want it.",
                rule,
                value["file"].as_str().unwrap_or_default()
            ),
            None => println!("Removed \"{}\".", rule),
        }
        return code;
    }
    println!(
        "Enforced settings: {}",
        value["source"].as_str().unwrap_or_default()
    );
    if let Some(error) = value["source_error"].as_str() {
        println!("  ✗ {}", error);
    }
    for client in value["clients"].as_array().into_iter().flatten() {
        // Claude Code porte des règles `deny`, Codex des réglages coupés.
        let (rules, what, name) = match client["deny"].as_array() {
            Some(rules) => (rules.clone(), "denied tools", "rule"),
            None => (
                client["settings"].as_array().cloned().unwrap_or_default(),
                "disabled",
                "label",
            ),
        };
        println!(
            "{}, {} in {}: {}",
            client["name"].as_str().unwrap_or_default(),
            what,
            client["file"].as_str().unwrap_or_default(),
            if rules.is_empty() { "none" } else { "" }
        );
        for rule in rules {
            println!(
                "  {:<8} {}{}",
                rule["state"].as_str().unwrap_or_default(),
                rule[name].as_str().unwrap_or_default(),
                rule["detail"]
                    .as_str()
                    .map(|detail| format!("  ({})", detail))
                    .unwrap_or_default()
            );
        }
    }
    code
}

fn import_subagents_json() -> Answer {
    let agents = match agents_root() {
        Ok(agents) => agents,
        Err(answer) => return answer,
    };
    let Some(home) = dirs::home_dir() else {
        return fail("failed", "Cannot find home directory");
    };
    let claude = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    match subagents::import_existing(&agents, &home, &claude) {
        Ok(outcome) => {
            let sync_res = if !outcome.imported.is_empty() && sync::is_set_up() {
                Some(sync_value(&sync::sync_now()))
            } else {
                None
            };
            (
                0,
                json!({
                    "ok": true,
                    "imported": outcome.imported,
                    "skipped": outcome.skipped,
                    "sync": sync_res,
                }),
            )
        }
        Err(error) => fail("failed", error),
    }
}

/// Une commande `McpHub agents <commande> ... --json` : écrit un seul document JSON sur la
/// sortie standard et rend le code de sortie. `None` pour une commande qui n'a pas de
/// variante `--json`.
pub fn run_json(command: &str, args: &[String]) -> Option<i32> {
    let apply = args.iter().any(|arg| arg == "--apply");
    let (code, value) = match command {
        "sync" => sync_json(),
        "setup" => setup_json(args),
        "uninstall" => uninstall_json(args),
        "import-subagents" => import_subagents_json(),
        "cost" => return Some(cost::cost_cli(true)),
        "update-skills" | "update-plugins" => {
            let kind = if command == "update-skills" {
                Kind::Skill
            } else {
                Kind::Plugin
            };
            let only = positional(args, &[]);
            if apply {
                apply_update_json(kind, only)
            } else {
                check_json(kind, only)
            }
        }
        "add-skill" if apply => apply_skill_json(args),
        "add-skill" => stage_skill_json(args),
        "rollback-update" => rollback_json(args),
        "auto-update" => auto_update_json(),
        "move" => super::relocate::move_json(args),
        "enforced" => enforced_json(args),
        "profiles" => return Some(super::profiles::profiles_cli(args, true)),
        _ => return None,
    };
    println!("{}", value);
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(label: &str) -> TempDir {
        let dir =
            std::env::temp_dir().join(format!("mcphub-manage-{}-{}", label, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir.canonicalize().unwrap())
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn un_nom_n_est_jamais_un_chemin() {
        for name in ["release", "kit:review", "a_b-c.d", "AGENTS.md"] {
            assert!(valid_item_name(name), "{}", name);
        }
        for name in [
            "",
            "..",
            "a/b",
            "../x",
            "a\\b",
            ".hidden",
            "-rf",
            "a..b",
            "a\nb",
            "/etc/passwd",
        ] {
            assert!(!valid_item_name(name), "{:?}", name);
        }
        assert!(!valid_item_name(&"x".repeat(MAX_NAME_CHARS + 1)));
    }

    #[test]
    fn un_fichier_reste_dans_son_dossier() {
        for file in ["SKILL.md", "references/guide.md", "a/b/c.txt"] {
            assert!(valid_relative_file(file), "{}", file);
        }
        for file in ["", "/etc/hosts", "../x", "a/../../x", "./a", "a\\b", "a\0b"] {
            assert!(!valid_relative_file(file), "{:?}", file);
        }
    }

    #[test]
    fn la_relecture_liste_ce_qui_change_et_coupe_le_diff() {
        let dir = temp_dir("review");
        let agents = &dir.0;
        let stored = agents.join("vendor/demo");
        let staged = agents.join("vendor/.updates/demo");
        write(&stored.join("SKILL.md"), "---\nname: demo\n---\nv1\n");
        write(&stored.join("old.md"), "gone\n");
        write(&stored.join("same.md"), "same\n");
        write(
            &stored.join(vendor::SOURCE_FILE),
            r#"{"repo":"https://token@example.com/o/demo.git","commit":"1111111aaaa","path":"."}"#,
        );
        assert_eq!(review(Kind::Skill, agents, "demo"), None, "rien de préparé");

        write(&staged.join("SKILL.md"), "---\nname: demo\n---\nv2\n");
        write(&staged.join("same.md"), "same\n");
        write(&staged.join("run.sh"), "echo hi\n");
        write(
            &staged.join(vendor::SOURCE_FILE),
            r#"{"repo":"https://token@example.com/o/demo.git","commit":"2222222bbbb","path":"."}"#,
        );
        let long = "+line\n".repeat(DIFF_LIMIT_BYTES / 6 + 10);
        write(&agents.join("vendor/.updates/demo.diff"), &long);

        let seen = review(Kind::Skill, agents, "demo").expect("préparé");
        assert_eq!(seen["repo"], "https://example.com/o/demo.git", "sans jeton");
        assert_eq!(seen["from_commit"], "1111111aaaa");
        assert_eq!(seen["to_commit"], "2222222bbbb");
        assert_eq!(seen["new"], false);
        let changes: Vec<(String, String, bool)> = seen["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().to_string(),
                    f["change"].as_str().unwrap().to_string(),
                    f["text"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            changes,
            vec![
                ("SKILL.md".to_string(), "modified".to_string(), true),
                ("old.md".to_string(), "removed".to_string(), true),
                ("run.sh".to_string(), "added".to_string(), false),
            ]
        );
        assert_eq!(seen["diff_truncated"], true);
        assert_eq!(seen["diff_limit_bytes"], DIFF_LIMIT_BYTES);
        assert_eq!(seen["diff"].as_str().unwrap().len(), DIFF_LIMIT_BYTES);
        assert_eq!(seen["diff_bytes"], long.len());

        let trusting = |origin: Option<&str>| auto_update::Settings {
            auto: true,
            delay_days: 3,
            trusted: vec!["demo".to_string()],
            trusted_origins: origin
                .map(|repo| {
                    let origin = auto_update::Origin {
                        repo: repo.to_string(),
                        path: ".".to_string(),
                    };
                    ("skill:demo".to_string(), origin)
                })
                .into_iter()
                .collect(),
        };
        let listed = third_party(agents, &trusting(None));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["update_ready"], true);
        assert_eq!(listed[0]["staged_commit"], "2222222bbbb");
        assert_eq!(listed[0]["has_backup"], false);
        assert_eq!(listed[0]["trusted"], true);
        // Liée à une origine : la confiance vaut pour ce dépôt (noté sans jeton), pas un autre.
        let bound = third_party(agents, &trusting(Some("https://example.com/o/demo.git")));
        assert_eq!(bound[0]["trusted"], true);
        let elsewhere = third_party(agents, &trusting(Some("https://example.com/x/demo.git")));
        assert_eq!(elsewhere[0]["trusted"], false);
        write(
            &agents.join("vendor/.backups/demo/undone-20260101-000000/SKILL.md"),
            "x",
        );
        assert!(
            !has_backup(&agents.join("vendor"), "demo"),
            "une copie annulée ne se remet pas"
        );
        write(
            &agents.join("vendor/.backups/demo/1111111-20260101-000000/SKILL.md"),
            "x",
        );
        assert!(has_backup(&agents.join("vendor"), "demo"));
    }

    #[test]
    fn un_diff_coupe_reste_du_texte_valide() {
        assert_eq!(truncate_bytes("abc", 10), "abc");
        assert_eq!(truncate_bytes("aéé", 2), "a");
        assert_eq!(truncate_bytes("aéé", 3), "aé");
    }

    #[cfg(unix)]
    #[test]
    fn une_lecture_ne_sort_pas_du_dossier_par_un_lien() {
        let dir = temp_dir("read");
        let agents = dir.0.join("agents");
        write(&dir.0.join("outside.md"), "secret\n");
        write(&agents.join("rules/real.md"), "rules\n");
        std::os::unix::fs::symlink(dir.0.join("outside.md"), agents.join("rules/AGENTS.md"))
            .unwrap();
        let refused = read_inside(&agents, &agents.join("rules/AGENTS.md"), "rules/AGENTS.md")
            .expect_err("lien vers l'extérieur");
        assert_eq!(refused.status, 400, "{}", refused.message);
        assert_eq!(
            read_inside(&agents, &agents.join("rules/real.md"), "rules/real.md").as_deref(),
            Ok("rules\n")
        );
        assert_eq!(
            read_inside(&agents, &agents.join("rules/none.md"), "rules/none.md")
                .expect_err("absent")
                .status,
            404
        );
        write(
            &agents.join("rules/big.md"),
            &"x".repeat(skills::MAX_FILE_BYTES as usize + 1),
        );
        assert_eq!(
            read_inside(&agents, &agents.join("rules/big.md"), "rules/big.md")
                .expect_err("trop gros")
                .status,
            413
        );
    }

    #[test]
    fn le_premier_argument_libre_ignore_les_valeurs_d_options() {
        let args: Vec<String> = ["--skill", "demo", "owner/repo", "--json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(positional(&args, &["--skill"]), Some("owner/repo"));
        assert_eq!(positional(&args, &[]), Some("demo"));
        assert_eq!(positional(&args[3..], &[]), None);
    }

    #[test]
    fn subagent_item_renders_per_tool_and_rejects_traversal() {
        let dir = temp_dir("subagent-item");
        let agents = dir.0.join("agents");
        write(
            &agents.join("subagents/reviewer.md"),
            "---\nname: reviewer\ndescription: Checks PRs\nmodel: composer-2.5[fast=false]\nreadonly: true\n---\nReview carefully.\n",
        );

        let value = subagent_item(&agents, "reviewer").expect("valid subagent");
        assert_eq!(value["type"], "subagent");
        assert_eq!(value["name"], "reviewer");
        assert_eq!(value["file"], "reviewer.md");
        assert!(value["path"]
            .as_str()
            .unwrap()
            .ends_with("subagents/reviewer.md"));
        let claude = value["rendered_claude"].as_str().unwrap();
        assert!(!claude.contains("composer-2.5"));
        assert!(claude.contains("disallowedTools: Edit, Write, NotebookEdit"));
        let cursor = value["rendered_cursor"].as_str().unwrap();
        assert!(cursor.contains("model: composer-2.5[fast=false]"));

        assert_eq!(subagent_item(&agents, "../secret").unwrap_err().status, 404);
        assert_eq!(subagent_item(&agents, "missing").unwrap_err().status, 404);
    }
}
