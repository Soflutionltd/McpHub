//! Lecture seule des skills du dossier `agents`, pour un client qui ne les charge pas
//! depuis le disque (tableau de bord, application Claude, agent distant).
//!
//! Trois sources, par ordre de priorité quand deux skills portent le même nom :
//! `skills/<nom>/SKILL.md` (perso), `vendor/<nom>/SKILL.md` (vendor) et
//! `plugins/<plugin>/skills/<nom>/SKILL.md`, exposé sous `<plugin>:<nom>` comme Claude Code
//! nomme les skills de plugin.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Plus gros fichier rendu par `get_json`, pour qu'un appel tienne dans le contexte d'un modèle.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;

/// Opérations internes de McpHub (`mcphub_call` avec `server: "mcphub"`) qui servent les skills
/// à un agent dont l'application ne les lit pas sur son disque.
pub const LIST_TOOL: &str = "skills_list";
pub const READ_TOOL: &str = "skill_read";

/// Description d'un skill dans `list_json`, coupée au-delà : la liste entière doit tenir dans
/// une réponse, et le skill lu donne le reste.
const LIST_DESCRIPTION_CHARS: usize = 100;

/// Provenance d'un skill de tiers (dépôt amont, commit), rangée à la racine de son dossier par
/// le moteur : elle n'en fait pas partie et son adresse peut porter un identifiant.
const SOURCE_FILE: &str = "skill.source.json";

#[derive(Debug, Clone, PartialEq)]
pub struct AgentSkill {
    /// Nom à passer à `get_json` : `<nom>` ou `<plugin>:<nom>`.
    pub name: String,
    pub description: String,
    /// `perso`, `vendor` ou `plugin:<plugin>`.
    pub origin: String,
    pub dir: PathBuf,
}

fn sorted_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                // Reuse directory entry metadata. Follow linked folders as before.
                .filter(|e| match e.file_type() {
                    Ok(t) if !t.is_symlink() => t.is_dir(),
                    _ => e.path().is_dir(),
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs
}

/// Retire les guillemets d'un scalaire YAML écrit sur une ligne : `"a \"b\""`, `'it''s'` ou nu.
fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        return value[1..value.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\");
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].replace("''", "'");
    }
    value.to_string()
}

/// Un champ du front matter d'un SKILL.md. Gère les scalaires sur une ligne et les blocs
/// `>` / `|` que les plugins utilisent souvent.
pub fn frontmatter_field(text: &str, key: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    let mut body = lines.take_while(|l| l.trim() != "---");
    let rest = body
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?
        .trim();
    // Une valeur vide suivie de lignes indentées est un scalaire replié, comme `>`.
    if rest.is_empty() || rest.starts_with('>') || rest.starts_with('|') {
        let block: Vec<&str> = body
            .take_while(|l| l.trim().is_empty() || l.starts_with(' ') || l.starts_with('\t'))
            .map(|l| l.trim())
            .collect();
        let joiner = if rest.starts_with('|') { "\n" } else { " " };
        let text = block.join(joiner).trim().to_string();
        return (!text.is_empty()).then_some(text);
    }
    let value = unquote(rest);
    (!value.is_empty()).then_some(value)
}

/// `name` et `description` du front matter d'un SKILL.md.
pub fn parse_frontmatter(text: &str) -> (Option<String>, Option<String>) {
    (
        frontmatter_field(text, "name"),
        frontmatter_field(text, "description"),
    )
}

/// Ce qui suit le front matter d'un SKILL.md : le texte chargé quand le skill sert. Le
/// fichier entier s'il n'a pas de front matter fermé.
pub fn body(text: &str) -> &str {
    let mut lines = text.split_inclusive('\n');
    if lines.next().map(str::trim) != Some("---") {
        return text;
    }
    let mut offset = text.find('\n').map_or(text.len(), |at| at + 1);
    for line in lines {
        offset += line.len();
        if line.trim() == "---" {
            return &text[offset..];
        }
    }
    text
}

fn read_skill(
    dir: &Path,
    name: String,
    origin: String,
    keep: &mut impl FnMut(&str, &str, &str) -> bool,
) -> Option<AgentSkill> {
    let text = std::fs::read_to_string(dir.join("SKILL.md")).ok()?;
    if !keep(&name, &origin, &text) {
        return None;
    }
    let description = frontmatter_field(&text, "description");
    Some(AgentSkill {
        name,
        description: description.unwrap_or_default(),
        origin,
        dir: dir.to_path_buf(),
    })
}

/// Tous les skills du dossier des agents : perso d'abord, puis vendor, puis plugins.
/// Un skill de `vendor/` qui porte le nom d'un skill perso est laissé de côté.
pub fn list(root: &Path) -> Vec<AgentSkill> {
    list_filtered(root, |_, _, _| true)
}
pub fn list_filtered(root: &Path, keep: impl Fn(&str, &str, &str) -> bool) -> Vec<AgentSkill> {
    let mut seen = std::collections::HashSet::new();
    let mut skills: Vec<AgentSkill> = Vec::new();
    for (folder, origin) in [("skills", "perso"), ("vendor", "vendor")] {
        for dir in sorted_dirs(&root.join(folder)) {
            let name = dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            if seen.contains(&name) {
                continue;
            }
            if let Some(skill) = read_skill(&dir, name, origin.to_string(), &mut |n, o, text| {
                seen.insert(n.to_string());
                keep(n, o, text)
            }) {
                skills.push(skill);
            }
        }
    }
    for (name, origin, dir) in plugin_dirs(root) {
        if let Some(skill) = read_skill(&dir, name, origin, &mut |n, o, text| keep(n, o, text)) {
            skills.push(skill);
        }
    }
    // Native plugin agent descriptions are also accessible to clients without
    // a plugin loader. Never enumerate attachments or follow links for these.
    for (id, prefix, plugin) in plugin_sources(root) {
        let dir = plugin.join("agents");
        if !super::relay::valid_id(&id) || plugin.is_symlink() || dir.is_symlink() {
            continue;
        }
        let mut files = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|f| f.file_type().is_ok_and(|t| t.is_file()))
            .map(|f| f.file_name())
            .collect::<Vec<_>>();
        files.sort();
        for filename in files {
            let Some(stem) = filename
                .to_str()
                .and_then(|s| s.strip_suffix(".md"))
                .filter(|s| super::relay::valid_id(s))
            else {
                continue;
            };
            let Ok(text) = read_skill_file(&dir, &format!("{stem}.md")) else {
                continue;
            };
            let name = format!("{prefix}:agent:{stem}");
            let origin = format!("plugin:{id}");
            if keep(&name, &origin, &text) {
                skills.push(AgentSkill {
                    name,
                    description: frontmatter_field(&text, "description").unwrap_or_default(),
                    origin,
                    dir: dir.clone(),
                });
            }
        }
    }
    skills
}

fn agent_filename(skill: &AgentSkill) -> Option<String> {
    let id = skill.origin.strip_prefix("plugin:")?;
    let stem = skill
        .name
        .strip_prefix(&format!("{id}:agent:"))
        .or_else(|| skill.name.strip_prefix(&format!("{id}:cursor:agent:")))?;
    (skill.dir.ends_with("agents") && super::relay::valid_id(stem)).then(|| format!("{stem}.md"))
}

// A client variant can ship different instructions under the same file name.
// Its namespace differs, but the owner (and therefore the switch) stays the same.
fn plugin_sources(root: &Path) -> Vec<(String, String, PathBuf)> {
    let mut sources = Vec::new();
    for dir in sorted_dirs(&root.join("plugins")) {
        let id = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let cursor = dir.join(super::plugins::CURSOR_DIR);
        if !dir.is_symlink()
            && !cursor.is_symlink()
            && cursor.join(".cursor-plugin/plugin.json").is_file()
        {
            sources.push((id.clone(), format!("{id}:cursor"), cursor));
        }
        sources.push((id.clone(), id, dir));
    }
    sources
}

/// Candidate directories. The caller checks SKILL.md when reading it.
pub fn plugin_dirs(root: &Path) -> Vec<(String, String, PathBuf)> {
    let mut dirs = Vec::new();
    for (plugin_name, prefix, plugin) in plugin_sources(root) {
        for dir in sorted_dirs(&plugin.join("skills")) {
            let name = format!(
                "{}:{}",
                prefix,
                dir.file_name().unwrap_or_default().to_string_lossy()
            );
            dirs.push((name, format!("plugin:{}", plugin_name), dir));
        }
    }
    dirs
}

/// Trouve un skill par son nom exact, ou par le nom nu d'un skill de plugin quand un seul
/// plugin le porte.
pub fn find<'a>(skills: &'a [AgentSkill], name: &str) -> Result<&'a AgentSkill, String> {
    if let Some(skill) = skills.iter().find(|s| s.name == name) {
        return Ok(skill);
    }
    let suffix = format!(":{}", name);
    let matches: Vec<&AgentSkill> = skills
        .iter()
        .filter(|s| s.name.ends_with(&suffix) && !s.name.contains(":cursor:"))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(format!("No agent skill named '{}'.", name)),
        many => Err(format!(
            "'{}' exists in several plugins: {}. Pass the full name.",
            name,
            many.iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Fichiers du dossier du skill autres que SKILL.md, relatifs et triés.
pub(crate) fn skill_files(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            // Les liens ne sont pas suivis : un lien vers un dossier parent ne finirait jamais.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(dir) {
                let rel = rel.to_string_lossy().to_string();
                if rel != "SKILL.md" {
                    files.push(rel);
                }
            }
        }
    }
    files.sort();
    files
}

/// Lit un fichier du dossier du skill. `file` est relatif au dossier et ne peut pas en
/// sortir (ni `..`, ni chemin absolu, ni lien symbolique qui pointe dehors).
pub(crate) fn read_skill_file(dir: &Path, file: &str) -> Result<String, String> {
    let rel = Path::new(file);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!(
            "'{}' must be a path inside the skill folder, e.g. references/guide.md.",
            file
        ));
    }
    let root = dir
        .canonicalize()
        .map_err(|e| format!("Skill folder unreadable: {}", e))?;
    let path = dir
        .join(rel)
        .canonicalize()
        .map_err(|_| format!("No file '{}' in this skill.", file))?;
    if !path.starts_with(&root) || !path.is_file() {
        return Err(format!("'{}' is not a file inside the skill folder.", file));
    }
    let size = path.metadata().map(|m| m.len()).unwrap_or(0);
    if size > MAX_FILE_BYTES {
        return Err(format!(
            "'{}' is {} KB, above the {} KB limit of one call.",
            file,
            size / 1024,
            MAX_FILE_BYTES / 1024
        ));
    }
    std::fs::read_to_string(&path).map_err(|_| format!("'{}' is not a text file.", file))
}

pub fn list_json(root: &Path) -> Value {
    list_rows(&list(root))
}
fn list_rows(skills: &[AgentSkill]) -> Value {
    json!({
        "count": skills.len(),
        "skills": skills.iter().map(|s| json!({
            "name": s.name,
            "description": shortened(&s.description, LIST_DESCRIPTION_CHARS),
            "origin": s.origin,
        })).collect::<Vec<_>>(),
    })
}

/// `text` coupé à `limit` caractères, la coupe marquée par `...`.
fn shortened(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}...", text[..end].trim_end()),
        None => text.to_string(),
    }
}

pub fn get_json(root: &Path, name: &str, file: Option<&str>) -> Result<Value, String> {
    read_from(&list(root), name, file)
}
fn read_from(skills: &[AgentSkill], name: &str, file: Option<&str>) -> Result<Value, String> {
    let skill = find(skills, name)?;
    if let Some(agent) = agent_filename(skill) {
        if file.is_some() {
            return Err("No attachment on an agent instruction".into());
        }
        return Ok(
            json!({"name":skill.name,"origin":skill.origin,"content":read_skill_file(&skill.dir,&agent)?,"files":[]}),
        );
    }
    match file {
        Some(file) if !served(&skill.dir, file) => {
            Err(format!("No file '{}' in this skill.", file))
        }
        Some(file) => Ok(json!({
            "name": skill.name,
            "file": file,
            "content": read_skill_file(&skill.dir, file)?,
        })),
        None => Ok(json!({
            "name": skill.name,
            "origin": skill.origin,
            "content": read_skill_file(&skill.dir, "SKILL.md")?,
            "files": skill_files(&skill.dir)
                .into_iter()
                .filter(|file| served(&skill.dir, file))
                .collect::<Vec<_>>(),
        })),
    }
}

/// Faux pour ce que `get_json` ne rend jamais : un fichier ou un dossier caché (`.git`, que
/// `skill_files` ne liste pas non plus) et la provenance du skill, quelle que soit la casse
/// du nom ou le lien qui y mène (un disque de macOS ne distingue pas la casse).
fn served(dir: &Path, file: &str) -> bool {
    let hidden = Path::new(file).components().any(|part| {
        matches!(part, std::path::Component::Normal(name) if name.to_string_lossy().starts_with('.'))
    });
    let source = file.eq_ignore_ascii_case(SOURCE_FILE)
        || matches!(
            (dir.join(file).canonicalize(), dir.join(SOURCE_FILE).canonicalize()),
            (Ok(asked), Ok(source)) if asked == source
        );
    !hidden && !source
}

pub fn plugin_reference(name: &str) -> bool {
    name.len() <= 270
        && name.split(':').all(super::relay::valid_id)
        && matches!(
            name.split(':').collect::<Vec<_>>().as_slice(),
            [_, _] | [_, "agent" | "cursor", _] | [_, "cursor", "agent", _]
        )
}

pub fn plugin_instruction(
    root: &Path,
    visible: &[AgentSkill],
    args: &Value,
) -> Result<Value, String> {
    let missing = "Plugin instruction unavailable";
    let name = args["name"]
        .as_str()
        .filter(|n| plugin_reference(n))
        .ok_or(missing)?;
    let (id, _) = name.split_once(':').ok_or(missing)?;
    let skill = visible
        .iter()
        .find(|s| s.name == name && s.origin.strip_prefix("plugin:") == Some(id))
        .ok_or(missing)?;
    let plugins = root.join("plugins");
    let file = agent_filename(skill).unwrap_or_else(|| "SKILL.md".into());
    let path = skill.dir.join(&file);
    if args.get("file").is_some()
        || !path.starts_with(plugins.join(id))
        || path
            .ancestors()
            .take_while(|p| *p != root)
            .any(Path::is_symlink)
    {
        return Err(missing.into());
    }
    Ok(
        json!({"name": name, "origin": skill.origin, "content": read_skill_file(&skill.dir, &file)?}),
    )
}

pub fn is_skill_tool(tool: &str) -> bool {
    matches!(tool, LIST_TOOL | READ_TOOL)
}

pub fn list_reply(skills: &[AgentSkill]) -> Value {
    let mut listed = list_rows(skills);
    listed["next"]=json!(format!("mcphub_call server=mcphub tool={} arguments={{\"name\": \"<skill>\"}} before a task the skill covers.",READ_TOOL));
    listed
}
/// `skills_list` et `skill_read` sur le dossier des agents `root`.
pub fn call(root: &Path, tool: &str, arguments: &Value) -> Result<Value, String> {
    call_from(&list(root), tool, arguments)
}
pub fn call_from(available: &[AgentSkill], tool: &str, arguments: &Value) -> Result<Value, String> {
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    match tool {
        LIST_TOOL => Ok(list_reply(available)),
        READ_TOOL => {
            let name = text("name").ok_or_else(|| {
                format!(
                    "name required (a skill of {}); file is optional, a path inside the skill folder",
                    LIST_TOOL
                )
            })?;
            read_from(available, name, text("file"))
        }
        other => Err(format!("unknown skill tool {}", other)),
    }
}

/// Les deux opérations telles que `mcphub_search` les rend quand la demande parle de skills.
pub fn search_entries(query: &str) -> Vec<Value> {
    let query = query.to_lowercase();
    if !["skill", "playbook"]
        .iter()
        .any(|word| query.contains(word))
    {
        return Vec::new();
    }
    vec![
        json!({
            "server": "mcphub",
            "tool": LIST_TOOL,
            "description": "List the user's agent skills (playbooks for recurring tasks): name, description, origin. No arguments.",
        }),
        json!({
            "server": "mcphub",
            "tool": READ_TOOL,
            "description": "Read one agent skill: its SKILL.md and the list of its other files. Arguments: name, and file (a path inside the skill folder) to read one of those files.",
        }),
    ]
}

/// Skills rendus au plus par une recherche (`mcphub_search`) : elle cherche d'abord des outils.
pub const SEARCH_LIMIT: usize = 3;

/// Description d'un skill dans un résultat de recherche, coupée comme celle d'un outil.
const SEARCH_DESCRIPTION_CHARS: usize = 120;

/// Un skill tel que `mcphub_search` le rend quand la demande le nomme ou le décrit : l'appel
/// `mcphub_call` qui le lit, arguments compris.
pub fn search_entry(skill: &AgentSkill) -> Value {
    json!({
        "server": "mcphub",
        "tool": READ_TOOL,
        "arguments": { "name": skill.name },
        "description": format!(
            "Agent skill (playbook) to read before a task it covers. {}",
            shortened(&skill.description, SEARCH_DESCRIPTION_CHARS)
        ),
    })
}

/// La ligne qui annonce les skills à un agent dont l'application ne les lit pas sur son
/// disque : leur nombre et comment les demander, jamais leur liste (elle coûterait à chaque
/// conversation ce que l'annonce évite). Rien quand il n'y a aucun skill. Le client McpHub
/// écrit la même ligne pour l'application qui le lance (`skillsNotice` de `client/skills.js`).
pub fn notice(root: &Path) -> Option<String> {
    discovery_notice(list(root).len())
}

pub fn discovery_notice(count: usize) -> Option<String> {
    let plural = if count == 1 { "" } else { "s" };
    (count>0).then(||format!("The user has {count} agent skill{plural} (playbooks) this app may need. Find by task with mcphub_search, then mcphub_call server \"mcphub\", tool \"skill_read\", arguments {{\"name\":\"<skill>\"}} before use. For the full list use skills_list."))
}

/// Use the last synchronization report. Never open individual skill bodies
/// or inject text from a third-party skill into startup instructions.
pub fn local_notice(root: &Path, client: &str) -> Option<String> {
    let tool = super::coverage::tool_of_client(client)?;
    let target = match tool {
        "claude" => "claude_code",
        "cursor" => "cursor",
        other => other,
    };
    let mut hints = Vec::new();
    if matches!(tool, "cursor" | "codex") && root.join("rules/AGENTS.md").is_file() {
        hints.push(
            "If shared rules are only referenced, read the local AGENTS.md import before editing.",
        );
    }
    let catalog = root.join("catalog.json");
    if std::fs::metadata(&catalog).is_ok_and(|m| m.len() <= 4 * 1024 * 1024) {
        if let Some(data) = std::fs::read(catalog)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        {
            let missing = data["items"].as_array().is_some_and(|items| {
                items.iter().any(|i| {
                    i["type"] == "skill"
                        && i["origin"] != "external"
                        && i["targets"][target] == false
                })
            });
            if missing
                || (tool == "codex"
                    && data["items"].as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|i| i["type"] == "skill" && i["targets"].get(target).is_none())
                    }))
            {
                hints.push("For missing local skills use mcphub_search with server \"mcphub\" and the task, then skill_read.");
            }
        }
    }
    (!hints.is_empty()).then(|| hints.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Dossier temporaire supprimé à la fin du test.
    struct TempRoot(PathBuf);

    impl TempRoot {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> TempRoot {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = TempRoot(std::env::temp_dir().join(format!(
            "mcphub-agent-skills-{}-{}",
            std::process::id(),
            n
        )));
        let r = root.path();
        write(
            &r.join("skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: \"Déploie \\\"vite\\\"\"\n---\n# Deploy\n",
        );
        write(&r.join("skills/deploy/references/steps.md"), "étapes");
        write(
            &r.join("skills/.hidden/SKILL.md"),
            "---\nname: hidden\n---\n",
        );
        write(&r.join("skills/empty/README.md"), "no SKILL.md");
        write(
            &r.join("vendor/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: vendor copy\n---\n",
        );
        write(
            &r.join("vendor/stripe/SKILL.md"),
            "---\nname: stripe\ndescription: 'Stripe, it''s here'\n---\n",
        );
        write(
            &r.join("plugins/kit/skills/audit/SKILL.md"),
            "---\nname: audit\ndescription: >\n  Audits a page\n  in depth.\n---\n",
        );
        write(&r.join("plugins/kit/skills/audit/reference/a.md"), "A");
        write(
            &r.join("plugins/other/skills/audit/SKILL.md"),
            "---\nname: audit\ndescription: other\n---\n",
        );
        write(
            &r.join("plugins/other/skills/polish/SKILL.md"),
            "---\nname: polish\ndescription: |\n  line one\n  line two\n---\n",
        );
        root
    }

    #[cfg(unix)]
    #[test]
    fn les_fichiers_d_un_skill_ne_suivent_pas_les_liens_vers_des_dossiers() {
        let root = fixture();
        let dir = root.path().join("skills/deploy");
        std::os::unix::fs::symlink(&dir, dir.join("again")).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("references/back")).unwrap();
        assert_eq!(
            skill_files(&dir),
            vec!["again", "references/back", "references/steps.md"]
        );
    }

    #[test]
    fn plugin_reader_requires_an_exact_visible_instruction() {
        let root = fixture();
        let found = list(root.path());
        let read =
            |visible: &[AgentSkill], args: Value| plugin_instruction(root.path(), visible, &args);
        let args = json!({"name":"kit:audit"});
        let reply = read(&found, args.clone()).unwrap();
        assert_eq!(reply["origin"], "plugin:kit");
        assert!(reply.get("files").is_none());
        assert!(read(&[], args).is_err());
        for name in [
            "audit",
            "deploy",
            "kit:deploy",
            "kit:../audit",
            "bad:extra:audit",
        ] {
            assert!(read(&found, json!({"name":name})).is_err());
        }
        assert!(read(&found, json!({"name":"kit:audit","file":"reference/a.md"})).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn plugin_reader_refuses_linked_folders() {
        let root = fixture();
        std::os::unix::fs::symlink(
            root.path().join("skills/deploy"),
            root.path().join("plugins/kit/skills/linked"),
        )
        .unwrap();
        assert!(plugin_instruction(
            root.path(),
            &list(root.path()),
            &json!({"name":"kit:linked"})
        )
        .is_err());
    }

    #[test]
    fn cursor_variants_keep_their_own_contents_and_share_one_switch() {
        let root = fixture();
        let dir = root.path().join("plugins/kit");
        write(&dir.join("cursor/.cursor-plugin/plugin.json"), "{}");
        write(&dir.join("cursor/skills/audit/SKILL.md"), "Cursor review");
        write(&dir.join("cursor/agents/expert.md"), "Cursor expert");
        write(&dir.join("agents/expert.md"), "General expert");
        for (id, body) in [
            ("kit:cursor:audit", "Cursor review"),
            ("kit:cursor:agent:expert", "Cursor expert"),
            ("kit:agent:expert", "General expert"),
        ] {
            let item = get_json(root.path(), id, None).unwrap();
            assert_eq!(item["origin"], "plugin:kit");
            assert_eq!(item["content"], body);
        }
        assert!(
            list_filtered(root.path(), |_, origin, _| origin != "plugin:kit")
                .iter()
                .all(|s| !s.name.starts_with("kit:"))
        );
    }

    #[test]
    fn liste_perso_vendor_et_plugins_par_ordre_de_priorite() {
        let root = fixture();
        let skills = list(root.path());
        let names: Vec<(&str, &str)> = skills
            .iter()
            .map(|s| (s.name.as_str(), s.origin.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("deploy", "perso"),
                ("stripe", "vendor"),
                ("kit:audit", "plugin:kit"),
                ("other:audit", "plugin:other"),
                ("other:polish", "plugin:other"),
            ]
        );
        assert_eq!(skills[0].description, "Déploie \"vite\"");
        assert_eq!(skills[1].description, "Stripe, it's here");
        assert_eq!(skills[2].description, "Audits a page in depth.");
        assert_eq!(skills[4].description, "line one\nline two");
        assert_eq!(
            frontmatter_field(
                "---\ndescription:\n  Ships it,\n  twice.\nname: x\n---\n",
                "description"
            )
            .as_deref(),
            Some("Ships it, twice."),
            "valeur sur les lignes suivantes, sans `>`"
        );
        assert_eq!(
            frontmatter_field("---\ndescription:\nname: x\n---\n", "description"),
            None
        );
    }

    #[test]
    fn trouve_un_nom_nu_de_plugin_seulement_s_il_est_unique() {
        let root = fixture();
        let skills = list(root.path());
        assert_eq!(find(&skills, "polish").unwrap().name, "other:polish");
        assert!(find(&skills, "audit")
            .unwrap_err()
            .contains("kit:audit, other:audit"));
        assert!(find(&skills, "missing").is_err());
    }

    #[test]
    fn rend_le_skill_avec_ses_fichiers_et_lit_un_fichier() {
        let root = fixture();
        let skill = get_json(root.path(), "deploy", None).unwrap();
        assert_eq!(skill["origin"], "perso");
        assert!(skill["content"].as_str().unwrap().contains("# Deploy"));
        assert_eq!(skill["files"], json!(["references/steps.md"]));
        let file = get_json(root.path(), "deploy", Some("references/steps.md")).unwrap();
        assert_eq!(file["content"], "étapes");
    }

    #[test]
    fn refuse_les_chemins_hors_du_dossier_du_skill() {
        let root = fixture();
        for bad in [
            "../../vendor/stripe/SKILL.md",
            "/etc/hosts",
            "references/../../x",
        ] {
            assert!(
                get_json(root.path(), "deploy", Some(bad)).is_err(),
                "{}",
                bad
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                root.path().join("vendor/stripe/SKILL.md"),
                root.path().join("skills/deploy/link.md"),
            )
            .unwrap();
            assert!(get_json(root.path(), "deploy", Some("link.md")).is_err());
        }
    }

    #[test]
    fn list_limit_does_not_change_skill_documents() {
        let root = fixture();
        let prefix = "é猫".repeat(50);
        assert_eq!(shortened(&prefix, LIST_DESCRIPTION_CHARS), prefix);
        let desc = format!("{prefix} déploiement");
        let text = format!("---\ndescription: {desc}\n---\nBody");
        write(
            &root.path().join("plugins/kit/skills/audit/SKILL.md"),
            &text,
        );
        let data = list_json(root.path());
        let row = data["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["name"] == "kit:audit")
            .unwrap();
        assert_eq!(row["description"], format!("{prefix}..."));
        assert_eq!(
            find(&list(root.path()), "kit:audit").unwrap().description,
            desc
        );
        assert_eq!(
            get_json(root.path(), "kit:audit", None).unwrap()["content"],
            text
        );
    }

    #[test]
    fn les_operations_du_hub_listent_et_lisent() {
        let root = fixture();
        let r = root.path();
        let long = "mot ".repeat(200);
        write(
            &r.join("skills/long/SKILL.md"),
            &format!("---\nname: long\ndescription: {}\n---\n", long.trim()),
        );
        let listed = call(r, LIST_TOOL, &json!({})).unwrap();
        assert_eq!(listed["count"], 6);
        assert_eq!(
            listed["skills"][0],
            json!({"name": "deploy", "description": "Déploie \"vite\"", "origin": "perso"})
        );
        // Une longue description est coupée : la liste doit tenir dans une réponse.
        let cut = listed["skills"][1]["description"].as_str().unwrap();
        assert!(cut.ends_with("...") && cut.chars().count() <= LIST_DESCRIPTION_CHARS + 3);
        assert!(listed["next"].as_str().unwrap().contains(READ_TOOL));

        let skill = call(r, READ_TOOL, &json!({"name": "kit:audit"})).unwrap();
        assert_eq!(skill["origin"], "plugin:kit");
        assert_eq!(skill["files"], json!(["reference/a.md"]));
        let file = call(
            r,
            READ_TOOL,
            &json!({"name": "deploy", "file": "references/steps.md"}),
        )
        .unwrap();
        assert_eq!(file["content"], "étapes");

        assert!(call(r, READ_TOOL, &json!({}))
            .unwrap_err()
            .contains("name required"));
        assert!(call(r, READ_TOOL, &json!({"name": "missing"}))
            .unwrap_err()
            .contains("No agent skill named"));
        assert!(call(r, READ_TOOL, &json!({"name": "deploy", "file": "../../x"})).is_err());
        assert!(call(r, "skill_write", &json!({})).is_err());
        assert!(is_skill_tool(LIST_TOOL) && is_skill_tool(READ_TOOL));
        assert!(!is_skill_tool("servers_list"));
    }

    #[test]
    fn la_provenance_d_un_skill_de_tiers_n_est_jamais_rendue() {
        let root = fixture();
        let r = root.path();
        write(
            &r.join("vendor/stripe/skill.source.json"),
            r#"{"repo":"https://user:secret@example.com/kit.git"}"#,
        );
        write(&r.join("vendor/stripe/guide.md"), "guide");
        let skill = get_json(r, "stripe", None).unwrap();
        assert_eq!(skill["files"], json!(["guide.md"]));
        write(&r.join("vendor/stripe/.git/config"), "url = secret");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            r.join("vendor/stripe/skill.source.json"),
            r.join("vendor/stripe/origin.md"),
        )
        .unwrap();
        // Ni par son nom, ni dans une autre casse, ni par un lien, ni un fichier caché.
        for file in [
            "skill.source.json",
            "SKILL.SOURCE.JSON",
            "Skill.Source.Json",
            ".git/config",
            #[cfg(unix)]
            "origin.md",
        ] {
            let refused = get_json(r, "stripe", Some(file)).unwrap_err();
            assert!(refused.starts_with("No file "), "{} : {}", file, refused);
        }
        assert_eq!(
            get_json(r, "stripe", Some("guide.md")).unwrap()["content"],
            "guide"
        );
    }

    #[test]
    fn un_fichier_trop_gros_est_refuse_avec_sa_taille() {
        let root = fixture();
        let r = root.path();
        write(
            &r.join("skills/deploy/big.md"),
            &"x".repeat(MAX_FILE_BYTES as usize + 1),
        );
        let refused = get_json(r, "deploy", Some("big.md")).unwrap_err();
        assert!(refused.contains("KB limit"), "{}", refused);
    }

    #[test]
    fn la_recherche_ne_rend_les_operations_que_pour_une_demande_de_skills() {
        let found = search_entries("read a Skill");
        let tools: Vec<&str> = found.iter().filter_map(|e| e["tool"].as_str()).collect();
        assert_eq!(tools, vec![LIST_TOOL, READ_TOOL]);
        assert!(found.iter().all(|e| e["server"] == "mcphub"));
        assert_eq!(search_entries("user playbooks").len(), 2);
        assert!(search_entries("list invoices").is_empty());
    }

    #[test]
    fn local_hints_follow_delivery_without_exposing_content() {
        let root = fixture();
        let path = root.path();
        write(
            &path.join("catalog.json"),
            r#"{"items":[{"name":"test-hidden","type":"skill","targets":{"cursor":false,"claude_code":true}}]}"#,
        );
        assert!(local_notice(path, "claude-code").is_none());
        let hint = local_notice(path, "cursor").unwrap();
        assert!(hint.contains("mcphub_search") && !hint.contains("test-hidden"));
        write(&path.join("rules/AGENTS.md"), "private rule");
        let hint = local_notice(path, "codex").unwrap();
        assert!(hint.contains("AGENTS.md") && !hint.contains("private rule"));
        assert!(local_notice(path, "unknown").is_none());
    }

    #[test]
    fn l_annonce_dit_combien_et_comment_sans_nommer_les_skills() {
        let root = fixture();
        let line = notice(root.path()).unwrap();
        assert!(line.starts_with("The user has 5 agent skills "), "{}", line);
        assert!(line.contains(LIST_TOOL) && line.contains(READ_TOOL));
        assert!(!line.contains("deploy") && !line.contains("stripe"));
        // Une ligne courte : les instructions d'un serveur sont coupées à 4 096 caractères.
        assert!(line.chars().count() <= 260, "{}", line.chars().count());
        assert!(notice(&root.path().join("absent")).is_none());
        let one = fixture();
        std::fs::remove_dir_all(one.path().join("vendor")).unwrap();
        std::fs::remove_dir_all(one.path().join("plugins")).unwrap();
        assert!(notice(one.path())
            .unwrap()
            .contains("1 agent skill (playbooks)"));
    }
}
