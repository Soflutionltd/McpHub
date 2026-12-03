//! Plugins entiers rangés dans `plugins/<nom>/` du dossier `agents`.
//!
//! Un dossier de plugin est un plugin Claude Code (`.claude-plugin/plugin.json`, `skills/`,
//! `agents/`, `hooks/`...). Il peut aussi contenir :
//! - `cursor/` : le même plugin au format de Cursor (`.cursor-plugin/plugin.json`), lié tel
//!   quel dans `~/.cursor/plugins/local/<nom>` ;
//! - `plugin.source.json` : d'où vient un plugin de tiers, lu par `agents update-plugins`
//!   pour montrer le diff amont et l'appliquer sur demande.
//!
//! Claude Code installe les plugins depuis une place de marché : le fichier
//! `plugins/.claude-plugin/marketplace.json` est généré (place de marché `memorypilot`, nom et
//! contenu repris de MemoryPilot qui écrit le même fichier) et `claude plugin install /
//! update / uninstall` est piloté d'ici.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const MARKETPLACE: &str = "memorypilot";
pub const SOURCE_FILE: &str = "plugin.source.json";
pub const CURSOR_DIR: &str = "cursor";
pub const UPDATES_DIR: &str = ".updates";
const BACKUPS_DIR: &str = ".backups";
/// Versions précédentes gardées dans `plugins/.backups/` par plugin après une mise à jour.
const BACKUPS_KEPT: usize = 3;
/// Préfixe d'une copie mise de côté par `agents rollback-update`, gardée dans `.backups/`
/// sans compter parmi les `BACKUPS_KEPT` copies qu'une annulation peut remettre.
pub const UNDONE_PREFIX: &str = "undone-";
const NETWORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    pub name: String,
    pub dir: PathBuf,
    pub version: String,
    pub description: String,
    /// `cursor/` quand il contient `.cursor-plugin/plugin.json`.
    pub cursor_dir: Option<PathBuf>,
}

/// `plugin.source.json` d'un plugin de tiers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Source {
    /// URL Git du dépôt amont.
    pub repo: String,
    /// Commit dont vient la copie rangée.
    pub commit: String,
    /// Branche suivie par `agents update-plugins` (branche par défaut si absente).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Dossier du plugin Claude Code dans le dépôt.
    pub claude: String,
    /// Dossier du plugin Cursor dans le dépôt, s'il en a un.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

fn read_json(path: &Path) -> Option<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// Plugins de `root` (le dossier `plugins/`), triés par nom.
pub fn list(root: &Path) -> Vec<Plugin> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| e.path())
                .filter(|p| p.join(".claude-plugin").join("plugin.json").is_file())
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs.into_iter()
        .map(|dir| {
            let manifest =
                read_json(&dir.join(".claude-plugin").join("plugin.json")).unwrap_or(Value::Null);
            let folder = dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let cursor = dir.join(CURSOR_DIR);
            Plugin {
                name: manifest["name"].as_str().unwrap_or(&folder).to_string(),
                version: manifest["version"].as_str().unwrap_or("").to_string(),
                description: manifest["description"].as_str().unwrap_or("").to_string(),
                cursor_dir: cursor
                    .join(".cursor-plugin")
                    .join("plugin.json")
                    .is_file()
                    .then_some(cursor),
                dir,
            }
        })
        .collect()
}

pub fn read_source(dir: &Path) -> Option<Source> {
    std::fs::read_to_string(dir.join(SOURCE_FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// Fichiers sous `dir`, relatifs et triés, sauf `skip` (noms de premier niveau).
pub fn files(dir: &Path, skip: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(dir) else {
                continue;
            };
            if current == dir && skip.iter().any(|s| rel == Path::new(s)) {
                continue;
            }
            // Un plugin à la racine de son dépôt ne doit pas emporter l'historique du clone.
            if entry.file_name() == ".git" {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
            } else {
                out.push(rel.to_path_buf());
            }
        }
    }
    out.sort();
    out
}

/// Empreinte du contenu de la partie Claude Code d'un plugin (la copie `cursor/` et le
/// fichier source sont laissés de côté : ils ne demandent jamais de mise à jour de Claude).
pub fn claude_fingerprint(dir: &Path) -> String {
    fingerprint(dir, &[CURSOR_DIR, SOURCE_FILE])
}

/// Empreinte du contenu des fichiers sous `dir`, `skip` (noms de premier niveau) à part.
pub fn fingerprint(dir: &Path, skip: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for rel in files(dir, skip) {
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(std::fs::read(dir.join(&rel)).unwrap_or_default());
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

pub fn marketplace_path(root: &Path) -> PathBuf {
    root.join(".claude-plugin").join("marketplace.json")
}

/// Le `marketplace.json` généré, qui liste tous les plugins de `root`. Avec `hub`, un plugin
/// dont des serveurs partent est livré depuis sa copie sans eux (voir `plugin_servers`).
pub fn render_marketplace(root: &Path, hub: Option<&super::plugin_servers::Hub>) -> String {
    let plugins: Vec<Value> = list(root)
        .iter()
        .map(|p| {
            let folder = p
                .dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let source = super::plugin_servers::source_of(&folder, &p.dir, hub);
            let mut entry = json!({ "name": p.name, "source": source });
            if !p.version.is_empty() {
                entry["version"] = json!(p.version);
            }
            if !p.description.is_empty() {
                entry["description"] = json!(p.description);
            }
            entry
        })
        .collect();
    let doc = json!({
        "$schema": "https://anthropic.com/claude-code/marketplace.schema.json",
        "name": MARKETPLACE,
        "owner": { "name": "MemoryPilot" },
        "metadata": { "description": format!("Generated by MemoryPilot from {}. Do not edit: rewritten at each sync.", super::layout::shown(root)) },
        "plugins": plugins,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
}

// ─── CLI de Claude Code ──────────────────────────────────────────────────

/// Exécutable `claude` : `MCPHUB_CLAUDE_BIN` (ou `MEMORYPILOT_CLAUDE_BIN`, celui de
/// MemoryPilot), puis le PATH, puis les emplacements habituels de l'installeur.
fn claude_bin(home: &Path) -> Option<PathBuf> {
    let from_env = ["MCPHUB_CLAUDE_BIN", "MEMORYPILOT_CLAUDE_BIN"]
        .into_iter()
        .find_map(|key| std::env::var_os(key).filter(|v| !v.is_empty()));
    if let Some(bin) = from_env {
        return Some(PathBuf::from(bin));
    }
    if let Some(path) = std::env::var_os("PATH") {
        if let Some(dir) = std::env::split_paths(&path).find(|d| d.join("claude").is_file()) {
            return Some(dir.join("claude"));
        }
    }
    [
        home.join(".local/bin/claude"),
        home.join(".claude/local/claude"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

pub fn claude_cli(home: &Path, args: &[&str]) -> Result<(), String> {
    claude_cli_output(home, args).map(|_| ())
}

/// `claude_cli`, et ce que la commande a écrit sur sa sortie standard.
pub fn claude_cli_output(home: &Path, args: &[&str]) -> Result<String, String> {
    let bin = claude_bin(home).ok_or("claude command not found (set MCPHUB_CLAUDE_BIN)")?;
    let out = std::process::Command::new(&bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("claude {}: {}", args.join(" "), e))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if msg.is_empty() {
        msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    Err(format!(
        "claude {}: {}",
        args.join(" "),
        msg.chars().take(300).collect::<String>()
    ))
}

/// `claude plugin update --json` a-t-il répondu que le plugin était déjà à jour ? Claude Code
/// ne recopie un plugin que si sa version change : un contenu modifié à version égale reste
/// alors l'ancien dans son cache. Une réponse illisible n'est pas « à jour ».
pub fn update_was_noop(output: &str) -> bool {
    output.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|v| v["updateOutcome"] == "up_to_date")
    })
}

/// Le plugin a-t-il été désactivé dans Claude Code (`enabledPlugins` à `false`) ?
pub fn plugin_disabled(claude_dir: &Path, name: &str) -> bool {
    read_json(&claude_dir.join("settings.json")).is_some_and(|v| {
        v["enabledPlugins"][format!("{}@{}", name, MARKETPLACE)] == serde_json::json!(false)
    })
}

/// La place de marché `memorypilot` est-elle enregistrée dans Claude Code ?
pub fn marketplace_known(claude_dir: &Path) -> bool {
    read_json(&claude_dir.join("plugins/known_marketplaces.json"))
        .is_some_and(|v| v.get(MARKETPLACE).is_some())
}

/// Le dossier où Claude Code lit la place de marché `memorypilot`, s'il l'a noté.
pub fn marketplace_location(claude_dir: &Path) -> Option<PathBuf> {
    let known = read_json(&claude_dir.join("plugins/known_marketplaces.json"))?;
    let entry = known.get(MARKETPLACE)?;
    entry["source"]["path"]
        .as_str()
        .or_else(|| entry["installLocation"].as_str())
        .map(PathBuf::from)
}

/// `<name>@memorypilot` est-il installé dans Claude Code ?
pub fn plugin_installed(claude_dir: &Path, name: &str) -> bool {
    read_json(&claude_dir.join("plugins/installed_plugins.json")).is_some_and(|v| {
        v["plugins"]
            .get(format!("{}@{}", name, MARKETPLACE))
            .is_some()
    })
}

// ─── Mises à jour des plugins de tiers ───────────────────────────────────

/// Les identifiants d'une adresse (`https://jeton@hôte/…`) ne doivent paraître dans aucun
/// message : ni dans la commande citée, ni dans ce que Git répète sur sa sortie d'erreur.
fn without_credentials(text: &str, args: &[&str]) -> String {
    let mut clean = text.to_string();
    for arg in args {
        let masked = super::catalog::without_userinfo(arg);
        if masked == *arg {
            continue;
        }
        clean = clean.replace(arg, &masked);
        if let Some((_, rest)) = arg.split_once("://") {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            if let Some((userinfo, _)) = rest[..end].rsplit_once('@') {
                clean = clean.replace(&format!("{}@", userinfo), "");
            }
        }
    }
    clean
}

pub fn run(cmd: &str, args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut command = std::process::Command::new(cmd);
    command.args(args).stdin(std::process::Stdio::null());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let out = command
        .output()
        .map_err(|e| without_credentials(&format!("{} {}: {}", cmd, args.join(" "), e), args))?;
    if !out.status.success() {
        let message = format!(
            "{} {}: {}",
            cmd,
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return Err(without_credentials(&message, args));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Une commande Git qui parle à un serveur distant : abandonnée après `NETWORK_TIMEOUT`,
/// pour qu'un serveur qui ne répond plus ne garde jamais une passe en arrière-plan en vie.
pub fn run_network(args: &[&str]) -> Result<String, String> {
    use std::io::Read;
    let label = without_credentials(&format!("git {}", args.join(" ")), args);
    let mut child = std::process::Command::new("git")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {}", label, e))?;
    // Lire pendant que git tourne : un serveur qui écrit plus qu'un tube ne contient le
    // bloquerait sinon jusqu'au délai.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + NETWORK_TIMEOUT;
    let status = loop {
        match child.try_wait().map_err(|e| format!("{}: {}", label, e))? {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{}: no answer after {} s",
                    label,
                    NETWORK_TIMEOUT.as_secs()
                ));
            }
            None => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if !status.success() {
        return Err(without_credentials(
            &format!("{}: {}", label, stderr.trim()),
            args,
        ));
    }
    Ok(stdout)
}

/// Vrai quand `relative`, parcouru depuis `base`, est ou traverse un lien symbolique.
pub fn through_link(base: &Path, relative: &Path) -> bool {
    let mut walked = base.to_path_buf();
    relative.components().any(|part| {
        walked.push(part);
        std::fs::symlink_metadata(&walked).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// Copie un dossier sans ses liens symboliques : celui d'un dépôt amont pourrait pointer
/// vers n'importe quel fichier de la machine qui le clone.
pub(super) fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    for rel in files(from, &[]) {
        let is_link = std::fs::symlink_metadata(from.join(&rel))
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true);
        if is_link {
            continue;
        }
        let dest = to.join(&rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
        }
        std::fs::copy(from.join(&rel), &dest).map_err(|e| format!("{}: {}", dest.display(), e))?;
    }
    Ok(())
}

/// Construit `plugins/<work>/<folder>/` depuis la tête amont : le plugin tel qu'il serait
/// rangé, avec `plugin.source.json` sur le nouveau commit. `work` vaut `.updates` pour une
/// copie que l'utilisateur va relire.
pub fn stage(
    root: &Path,
    work: &str,
    folder: &str,
    source: &Source,
) -> Result<(PathBuf, Source), String> {
    let work = root.join(work);
    // Propre à ce processus : MemoryPilot peut préparer le même plugin au même moment.
    let clone = work.join(format!("{}.clone-{}", folder, std::process::id()));
    let staged = work.join(folder);
    let _ = std::fs::remove_dir_all(&clone);
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {}", work.display(), e))?;
    let clone_str = clone.to_string_lossy().to_string();
    let mut args = vec!["clone", "--quiet", "--depth", "1"];
    if let Some(branch) = &source.branch {
        args.extend(["--branch", branch.as_str()]);
    }
    args.extend(["--", source.repo.as_str(), clone_str.as_str()]);
    let copied = run_network(&args).and_then(|_| {
        let commit = run("git", &["rev-parse", "HEAD"], Some(&clone))?
            .trim()
            .to_string();
        for part in [Some(&source.claude), source.cursor.as_ref()]
            .into_iter()
            .flatten()
        {
            if through_link(&clone, Path::new(part)) {
                return Err(format!(
                    "{} of the repository is or goes through a symbolic link",
                    part
                ));
            }
        }
        copy_dir(&clone.join(&source.claude), &staged)?;
        if let Some(cursor) = &source.cursor {
            copy_dir(&clone.join(cursor), &staged.join(CURSOR_DIR))?;
        }
        Ok(commit)
    });
    let _ = std::fs::remove_dir_all(&clone);
    let commit = copied?;
    let updated = Source {
        commit,
        ..source.clone()
    };
    let text = serde_json::to_string_pretty(&updated).map_err(|e| e.to_string())? + "\n";
    std::fs::write(staged.join(SOURCE_FILE), text).map_err(|e| e.to_string())?;
    Ok((staged, updated))
}

/// Diff unifié entre le plugin rangé et la copie préparée (`git diff --no-index` sort avec
/// le code 1 quand ils diffèrent, ce qui n'est pas une erreur ici).
pub fn diff(old: &Path, new: &Path, stat: bool) -> Result<String, String> {
    let mut args = vec!["diff", "--no-index", "--no-color"];
    if stat {
        args.push("--stat=120");
    }
    let old_s = old.to_string_lossy().to_string();
    let new_s = new.to_string_lossy().to_string();
    args.extend([old_s.as_str(), new_s.as_str()]);
    let out = std::process::Command::new("git")
        .args(&args)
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

fn version_of(dir: &Path) -> String {
    read_json(&dir.join(".claude-plugin/plugin.json"))
        .and_then(|v| v["version"].as_str().map(str::to_string))
        .unwrap_or_else(|| "?".into())
}

/// Déplace la copie courante vers `.backups/<folder>/<version>-<date>` et garde les
/// `BACKUPS_KEPT` plus récentes de ce plugin.
fn backup(root: &Path, folder: &str, dir: &Path) -> Result<PathBuf, String> {
    let backups = root.join(BACKUPS_DIR).join(folder);
    std::fs::create_dir_all(&backups).map_err(|e| format!("{}: {}", backups.display(), e))?;
    let name = format!("{}-{}", version_of(dir), super::backup_stamp());
    let dest = backups.join(&name);
    std::fs::rename(dir, &dest).map_err(|e| format!("{}: {}", dest.display(), e))?;
    let mut olds: Vec<PathBuf> = std::fs::read_dir(&backups)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with(UNDONE_PREFIX))
        .map(|e| e.path())
        .collect();
    olds.sort_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
    while olds.len() > BACKUPS_KEPT {
        let _ = std::fs::remove_dir_all(olds.remove(0));
    }
    Ok(dest)
}

/// Remplace le plugin rangé `dir` par la copie préparée de `folder`. Rend l'endroit où
/// la copie précédente est partie.
pub fn apply_staged(root: &Path, folder: &str, dir: &Path) -> Result<PathBuf, String> {
    let staged = root.join(UPDATES_DIR).join(folder);
    let kept = backup(root, folder, dir)?;
    match std::fs::rename(&staged, dir) {
        Ok(()) => Ok(kept),
        Err(e) => {
            // Remettre la copie précédente : le plugin ne doit jamais manquer.
            let restored = std::fs::rename(&kept, dir).is_ok();
            Err(format!(
                "{} ({})",
                e,
                if restored {
                    "previous copy restored"
                } else {
                    "previous copy left in .backups"
                }
            ))
        }
    }
}

/// Point d'entrée de `agents update-plugins [nom] [--apply]`. Sans `--apply` : va chercher
/// la tête amont de chaque plugin de tiers, affiche le résumé du diff et écrit le diff
/// complet à côté de la copie préparée. Avec `--apply` : remplace la copie rangée par la
/// copie préparée (la précédente est gardée dans `.backups/`), puis la synchronisation
/// habituelle met les outils à jour.
pub fn update_plugins(args: &[String]) -> i32 {
    let Some(agents) = super::agents_dir() else {
        eprintln!("Cannot find home directory");
        return 1;
    };
    let root = agents.join("plugins");
    let apply = args.iter().any(|a| a == "--apply");
    // Le nom du plugin est le premier argument qui n'est pas une option.
    let only: Option<&String> = args.iter().find(|a| !a.starts_with("--"));
    let plugins: Vec<Plugin> = list(&root)
        .into_iter()
        .filter(|p| only.is_none_or(|n| *n == p.name))
        .collect();
    if plugins.is_empty() {
        eprintln!(
            "No plugin{} in {}",
            only.map(|n| format!(" named {}", n)).unwrap_or_default(),
            root.display()
        );
        return 2;
    }
    let mut status = 0;
    for plugin in plugins {
        let folder = plugin
            .dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let Some(source) = read_source(&plugin.dir) else {
            println!(
                "{}: no {} (own plugin), nothing to update",
                plugin.name, SOURCE_FILE
            );
            continue;
        };
        let staged = root.join(UPDATES_DIR).join(&folder);
        if apply {
            let Some(staged_source) = read_source(&staged) else {
                println!(
                    "{}: nothing staged, run update-plugins {} first and read the diff",
                    plugin.name, plugin.name
                );
                status = 1;
                continue;
            };
            match apply_staged(&root, &folder, &plugin.dir) {
                Ok(kept) => println!(
                    "{}: {} → {} applied (commit {}), previous copy in {}",
                    plugin.name,
                    plugin.version,
                    version_of(&plugin.dir),
                    &staged_source.commit[..staged_source.commit.len().min(7)],
                    kept.display()
                ),
                Err(e) => {
                    eprintln!("{}: apply failed: {}", plugin.name, e);
                    status = 1;
                }
            }
            continue;
        }
        match stage(&root, UPDATES_DIR, &folder, &source) {
            Ok((staged, upstream)) if upstream.commit == source.commit => {
                let _ = std::fs::remove_dir_all(&staged);
                println!(
                    "{} {}: up to date (commit {})",
                    plugin.name,
                    plugin.version,
                    &source.commit[..source.commit.len().min(7)]
                );
            }
            Ok((staged, upstream)) => {
                let full = diff(&plugin.dir, &staged, false).unwrap_or_default();
                let patch = root.join(UPDATES_DIR).join(format!("{}.diff", folder));
                let _ = std::fs::write(&patch, &full);
                println!(
                    "{}: {} → {} (commit {} → {})",
                    plugin.name,
                    plugin.version,
                    version_of(&staged),
                    &source.commit[..source.commit.len().min(7)],
                    &upstream.commit[..upstream.commit.len().min(7)]
                );
                match diff(&plugin.dir, &staged, true) {
                    Ok(stat) => print!("{}", stat),
                    Err(e) => eprintln!("  {}", e),
                }
                println!("  Full diff: {}", patch.display());
                println!(
                    "  Apply after review: McpHub agents update-plugins {} --apply",
                    plugin.name
                );
            }
            Err(e) => {
                eprintln!("{}: {}", plugin.name, e);
                status = 1;
            }
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn une_erreur_de_git_ne_cite_jamais_le_jeton_du_depot() {
        let repo = "https://x-access-token:ghp_secret@127.0.0.1:1/o/r.git";
        let error = run_network(&["ls-remote", "--", repo]).expect_err("le port 1 refuse");
        assert!(!error.contains("ghp_secret"), "{}", error);
        assert!(!error.contains("x-access-token"), "{}", error);
        assert!(error.contains("https://127.0.0.1:1/o/r.git"), "{}", error);
        let local = run("git", &["ls-remote", "--", repo], None).expect_err("le port 1 refuse");
        assert!(!local.contains("ghp_secret"), "{}", local);
        assert_eq!(
            without_credentials(
                "fatal: 'https://jeton@hote/o/r/' introuvable",
                &["https://jeton@hote/o/r"]
            ),
            "fatal: 'https://hote/o/r/' introuvable"
        );
    }

    struct TempRoot(PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_root() -> TempRoot {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        TempRoot(std::env::temp_dir().join(format!("mcphub-plugins-{}-{}", std::process::id(), n)))
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn liste_les_plugins_avec_leur_variante_cursor() {
        let root = temp_root();
        let r = &root.0;
        write(
            &r.join("kit/.claude-plugin/plugin.json"),
            r#"{"name":"kit","version":"1.2.0","description":"Kit"}"#,
        );
        write(&r.join("kit/cursor/.cursor-plugin/plugin.json"), "{}");
        write(
            &r.join("solo/.claude-plugin/plugin.json"),
            r#"{"name":"solo"}"#,
        );
        write(&r.join("not-a-plugin/README.md"), "x");
        write(
            &r.join(".updates/kit/.claude-plugin/plugin.json"),
            r#"{"name":"kit"}"#,
        );
        let plugins = list(r);
        assert_eq!(
            plugins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["kit", "solo"]
        );
        assert_eq!(plugins[0].version, "1.2.0");
        assert_eq!(
            plugins[0].cursor_dir.as_deref(),
            Some(r.join("kit/cursor").as_path())
        );
        assert!(plugins[1].cursor_dir.is_none());
        let market: Value = serde_json::from_str(&render_marketplace(
            r,
            Some(&crate::agents::plugin_servers::Hub::default()),
        ))
        .unwrap();
        assert_eq!(market["name"], MARKETPLACE);
        assert_eq!(
            market["plugins"][0],
            json!({"name": "kit", "source": "./kit", "version": "1.2.0", "description": "Kit"})
        );
        assert_eq!(
            market["plugins"][1],
            json!({"name": "solo", "source": "./solo"})
        );
    }

    #[test]
    fn les_copies_sautent_le_dossier_git() {
        let root = temp_root();
        write(&root.0.join("repo/.git/HEAD"), "ref");
        write(&root.0.join("repo/skills/a/SKILL.md"), "a");
        assert_eq!(
            files(&root.0.join("repo"), &[]),
            vec![PathBuf::from("skills/a/SKILL.md")]
        );
    }

    #[test]
    fn l_empreinte_ignore_la_copie_cursor_et_le_fichier_source() {
        let root = temp_root();
        let dir = root.0.join("kit");
        write(&dir.join(".claude-plugin/plugin.json"), "{}");
        write(&dir.join("skills/a/SKILL.md"), "one");
        let before = claude_fingerprint(&dir);
        write(&dir.join("cursor/.cursor-plugin/plugin.json"), "{}");
        write(&dir.join(SOURCE_FILE), "{}");
        assert_eq!(claude_fingerprint(&dir), before);
        write(&dir.join("skills/a/SKILL.md"), "two");
        assert_ne!(claude_fingerprint(&dir), before);
    }

    #[test]
    fn les_sauvegardes_gardent_les_trois_dernieres() {
        let root = temp_root();
        let r = &root.0;
        // Une copie mise de côté par une annulation n'est pas l'une des trois.
        let undone = r
            .join(BACKUPS_DIR)
            .join("kit")
            .join(format!("{}20260101-000000", UNDONE_PREFIX));
        std::fs::create_dir_all(&undone).unwrap();
        for i in 0..5 {
            let dir = r.join("kit");
            write(
                &dir.join(".claude-plugin/plugin.json"),
                &format!(r#"{{"version":"1.{}"}}"#, i),
            );
            backup(r, "kit", &dir).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        write(
            &r.join("kit-pro/.claude-plugin/plugin.json"),
            r#"{"version":"9.0"}"#,
        );
        backup(r, "kit-pro", &r.join("kit-pro")).unwrap();
        let left: Vec<String> = std::fs::read_dir(r.join(BACKUPS_DIR).join("kit"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.starts_with(UNDONE_PREFIX))
            .collect();
        assert_eq!(left.len(), BACKUPS_KEPT);
        assert!(undone.is_dir(), "la copie annulée est laissée en place");
        assert!(
            left.iter()
                .all(|n| !n.starts_with("1.0-") && !n.starts_with("1.1-")),
            "{:?}",
            left
        );
        assert_eq!(
            std::fs::read_dir(r.join(BACKUPS_DIR).join("kit-pro"))
                .unwrap()
                .count(),
            1,
            "les sauvegardes d'un autre plugin ne sont pas touchées"
        );
    }
}
