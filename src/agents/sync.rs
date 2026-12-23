//! Les règles et les skills de l'utilisateur, pour tous ses agents de code.
//!
//! Le dossier `agents` (voir `layout.rs` pour son emplacement) contient `rules/AGENTS.md`, `skills/<nom>/SKILL.md` (format Agent
//! Skills), `vendor/<nom>/SKILL.md` (skills importés, liés comme les siens) et
//! `plugins/<nom>/` (plugins entiers, voir `plugins.rs`) : Claude Code les installe comme
//! plugins de la place de marché locale, Cursor lie leur variante `cursor/`
//! dans `~/.cursor/plugins/local/`, et les autres outils reçoivent leurs skills.
//! McpHub n'en fournit aucun : il crée seulement le dossier vide et le branche dans les outils
//! choisis.
//! `enforced.json`, s'il existe, liste les réglages imposés aux clients (voir `enforced.rs`) :
//! les outils refusés à Claude Code sont reportés dans `permissions.deny` de ses réglages, les
//! serveurs MCP, outils et plugins coupés à Codex dans son `config.toml`.
//!
//! `McpHub agents setup [--tools a,b] [--dry-run]` : crée le dossier s'il manque (ne touche
//! jamais à un dossier existant), branche les outils, écrit `agents/.manifest.json`.
//!
//! `McpHub agents sync` : compare les entrées (AGENTS.md, noms des skills, outils) au manifeste
//! et n'écrit rien quand elles correspondent. N'échoue jamais : code 0, erreurs au journal.
//!
//! `McpHub agents uninstall [--tools a,b]` : retire exactement ce que le manifeste liste et
//! qui n'a pas été modifié, jamais le dossier lui-même.
//!
//! Keep the existing marketplace identity when moving an older installation.
//! Client registries and cached plugins must be migrated together, separately from a move.

use super::coverage::{self, Content, State};
use super::{
    catalog, enforced, enforced_codex as codex, layout, link, plugin_servers, plugins, subagents,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const MANIFEST_FILE: &str = ".manifest.json";
const SYNC_LOG: &str = "agents-sync.log";
const MANIFEST_VERSION: u32 = 1;
/// Révision de la façon de brancher les outils, comptée dans l'empreinte : l'augmenter fait
/// refaire le branchement des installations existantes à leur synchronisation suivante.
/// 2 : Gemini CLI reçoit les règles en bloc et plus par import.
/// 3 : Windsurf / Devin reçoit les règles, qu'il n'avait pas.
/// 4 : les skills d'un plugin sont liés dans `~/.agents/skills` pour les outils qui ne lisent
/// que ce dossier, que le plugin ait ou non une variante Cursor.
/// 5 : les sous-agents (`subagents/*.md`) sont générés dans `~/.claude/agents/` et `~/.cursor/agents/`.
const WIRING_REVISION: u32 = 5;
/// Que Cursor lise `~/.cursor/rules/agents.mdc` n'est pas documenté. Interrupteur unique :
/// à false, la synchronisation suivante retire la règle générée.
const CURSOR_RULE_FROM_AGENTS_MD: bool = true;
const BLOCK_BEGIN: &str = "<!-- MemoryPilot agents: begin -->";
const BLOCK_END: &str = "<!-- MemoryPilot agents: end -->";
const IMPORT_MARKER: &str = "<!-- MemoryPilot agents: your rules, imported from MemoryPilot -->";
const LINKED_RULE_NAME: &str = "memorypilot-agents.md";
const RULES_TEMPLATE: &str = "<!--
Your personal rules for every coding agent, in plain Markdown.
MemoryPilot wires this file into the tools you picked (Claude Code, Codex,
Cursor, Gemini CLI, ...). Nothing here comes from MemoryPilot: write your own.

Example:
- Answer in English, keep explanations short.
- Run the tests before saying a change is done.

Skills go in ../skills/<name>/SKILL.md (Agent Skills format).
-->
";

/// (identifiant, nom affiché). Tous les outils sauf Claude Code lisent `~/.agents/skills`.
const TOOLS: &[(&str, &str)] = &[
    ("claude", "Claude Code"),
    ("cursor", "Cursor"),
    ("codex", "Codex"),
    ("gemini", "Gemini CLI"),
    ("copilot", "VS Code Copilot"),
    ("windsurf", "Windsurf / Devin"),
    ("opencode", "OpenCode"),
    ("cline", "Cline"),
    ("roo", "Roo Code"),
];
const SHARED_SKILLS: &str = "shared";

fn tool_name(id: &str) -> &str {
    TOOLS
        .iter()
        .find(|(t, _)| *t == id)
        .map(|(_, n)| *n)
        .unwrap_or(id)
}

struct Paths {
    home: PathBuf,
    agents: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    gemini: PathBuf,
    opencode: PathBuf,
    /// `config.json` du hub : le réglage des serveurs de plugins, et où ils sont repris.
    hub_config: PathBuf,
}

fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
}

impl Paths {
    fn from_env() -> Option<Paths> {
        let home = dirs::home_dir()?;
        Some(Paths {
            agents: layout::agents_dir()?,
            claude: env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex: env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            // GEMINI_CLI_HOME remplace le dossier personnel, `.gemini` reste.
            gemini: env_dir("GEMINI_CLI_HOME")
                .unwrap_or_else(|| home.clone())
                .join(".gemini"),
            opencode: env_dir("OPENCODE_CONFIG_DIR")
                .unwrap_or_else(|| home.join(".config").join("opencode")),
            hub_config: crate::instance::hub_dir().join("config.json"),
            home,
        })
    }

    fn rules(&self) -> PathBuf {
        self.agents.join("rules").join("AGENTS.md")
    }

    fn skills(&self) -> PathBuf {
        self.agents.join("skills")
    }

    fn plugins(&self) -> PathBuf {
        self.agents.join("plugins")
    }

    fn manifest(&self) -> PathBuf {
        self.agents.join(MANIFEST_FILE)
    }

    fn vscode_storage(&self, extension: &str) -> [PathBuf; 2] {
        [
            self.home
                .join("Library/Application Support/Code/User/globalStorage")
                .join(extension),
            self.home
                .join(".config/Code/User/globalStorage")
                .join(extension),
        ]
    }
}

fn on_path(command: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(command).is_file()))
        .unwrap_or(false)
}

/// Un outil n'est proposé que si son dossier de configuration ou sa commande existe.
fn detected(paths: &Paths, id: &str) -> bool {
    let home = &paths.home;
    match id {
        "claude" => paths.claude.is_dir() || on_path("claude"),
        "cursor" => home.join(".cursor").is_dir() || on_path("cursor"),
        "codex" => paths.codex.is_dir() || on_path("codex"),
        "gemini" => paths.gemini.is_dir() || on_path("gemini"),
        "copilot" => {
            home.join(".copilot").is_dir() || home.join(".vscode").is_dir() || on_path("code")
        }
        // Windsurf est devenu Devin Desktop : même agent que Devin CLI, configuré dans
        // `~/.config/devin` (règles, skills, MCP) et `~/.devin` (règles), l'ancien dossier
        // `~/.codeium/windsurf` restant lu. Source : docs.devin.ai/cli/extensibility/rules
        // et docs.devin.ai/desktop/devin-local/customization.
        "windsurf" => {
            devin_config(paths).is_dir()
                || home.join(".devin").is_dir()
                || home.join(".codeium/windsurf").is_dir()
                || on_path("devin")
                || on_path("windsurf")
        }
        "opencode" => paths.opencode.is_dir() || on_path("opencode"),
        "cline" => {
            home.join("Documents/Cline").is_dir()
                || paths
                    .vscode_storage("saoudrizwan.claude-dev")
                    .iter()
                    .any(|p| p.is_dir())
        }
        "roo" => {
            home.join(".roo").is_dir()
                || paths
                    .vscode_storage("rooveterinaryinc.roo-cline")
                    .iter()
                    .any(|p| p.is_dir())
        }
        _ => false,
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Entry {
    /// Lien `path` → `target` : lien symbolique, ou jonction de dossier sous Windows (voir
    /// `link.rs`).
    Link {
        tool: String,
        path: PathBuf,
        target: PathBuf,
        #[serde(default)]
        adopted: bool,
    },
    /// Commentaire marqueur + ligne `@import` ajoutés à la fin de `path`.
    Import {
        tool: String,
        path: PathBuf,
        text: String,
        #[serde(default)]
        created_file: bool,
    },
    /// Bloc généré entre marqueurs ; `sha256` du bloc entier.
    Block {
        tool: String,
        path: PathBuf,
        sha256: String,
        #[serde(default)]
        created_file: bool,
    },
    /// Fichier généré en entier.
    File {
        tool: String,
        path: PathBuf,
        sha256: String,
    },
    /// `value` ajoutée au tableau JSON `key` de `path`.
    JsonArray {
        tool: String,
        path: PathBuf,
        key: String,
        value: String,
        #[serde(default)]
        created_file: bool,
    },
    /// Dossier de plugin `path` installé dans Claude Code sous `<name>@<marketplace>` ;
    /// `sha256` de son contenu à la dernière installation ou mise à jour.
    ClaudePlugin {
        tool: String,
        path: PathBuf,
        name: String,
        sha256: String,
    },
    /// Règle `value` de `permissions.deny` du fichier de réglages `path` (voir `enforced.rs`).
    /// `adopted` : elle y était déjà, écrite à la main, et n'en sera jamais retirée.
    /// `created` : ce que la pose des règles a dû créer dans le fichier.
    DenyRule {
        tool: String,
        path: PathBuf,
        value: String,
        #[serde(default)]
        adopted: bool,
        #[serde(default, skip_serializing_if = "enforced::Created::is_nothing")]
        created: enforced::Created,
    },
    /// Fichier de sous-agent généré dans `~/.claude/agents/` ou `~/.cursor/agents/` depuis
    /// `<agents>/subagents/<name>.md`.
    SubagentFile {
        tool: String,
        path: PathBuf,
        name: String,
        sha256: String,
    },
    /// Réglage `setting` de Codex dans son fichier `path` (voir `enforced_codex.rs`).
    /// `adopted` : il y était déjà, écrit à la main, et n'en sera jamais retiré.
    /// `before` : ce que la pose a trouvé à sa place, rendu au retrait.
    CodexSetting {
        tool: String,
        path: PathBuf,
        setting: codex::Setting,
        #[serde(default)]
        adopted: bool,
        #[serde(default, skip_serializing_if = "codex::Before::is_unset")]
        before: codex::Before,
    },
}

impl Entry {
    fn tool(&self) -> &str {
        match self {
            Entry::Link { tool, .. }
            | Entry::Import { tool, .. }
            | Entry::Block { tool, .. }
            | Entry::File { tool, .. }
            | Entry::SubagentFile { tool, .. }
            | Entry::JsonArray { tool, .. }
            | Entry::ClaudePlugin { tool, .. }
            | Entry::DenyRule { tool, .. }
            | Entry::CodexSetting { tool, .. } => tool,
        }
    }

    fn path(&self) -> &Path {
        match self {
            Entry::Link { path, .. }
            | Entry::Import { path, .. }
            | Entry::Block { path, .. }
            | Entry::File { path, .. }
            | Entry::SubagentFile { path, .. }
            | Entry::JsonArray { path, .. }
            | Entry::ClaudePlugin { path, .. }
            | Entry::DenyRule { path, .. }
            | Entry::CodexSetting { path, .. } => path,
        }
    }
}

#[derive(Serialize, Deserialize, Default, Debug)]
struct Manifest {
    version: u32,
    agents_dir: PathBuf,
    tools: Vec<String>,
    /// Empreinte de tout ce dont le branchement découle : la synchronisation ne fait rien
    /// tant qu'elle correspond.
    inputs: String,
    entries: Vec<Entry>,
}

#[derive(Default)]
struct Report {
    skipped_owners: std::collections::BTreeMap<usize, String>,
    done: Vec<String>,
    skipped: Vec<String>,
    errors: Vec<String>,
}

struct Ctx<'a> {
    paths: &'a Paths,
    dry_run: bool,
    report: Report,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect()
}

fn display(paths: &Paths, path: &Path) -> String {
    match path.strip_prefix(&paths.home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Skills à lier, en (nom, dossier), triés : `skills/` puis `vendor/`. Un skill de `vendor/`
/// qui porte le nom d'un skill personnel est laissé de côté, comme dans `skills::list`.
fn list_skills(paths: &Paths) -> Vec<(String, PathBuf)> {
    let mut skills: Vec<(String, PathBuf)> = Vec::new();
    for folder in [paths.skills(), paths.agents.join("vendor")] {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let dir = folder.join(&name);
            if !name.starts_with('.')
                && dir.join("SKILL.md").is_file()
                && !skills.iter().any(|(known, _)| *known == name)
            {
                skills.push((name, dir));
            }
        }
    }
    skills.sort();
    skills
}

fn inputs_fingerprint(paths: &Paths, tools: &[String]) -> String {
    let rules = std::fs::read(paths.rules())
        .map(|b| sha256_hex(&b))
        .unwrap_or_else(|_| "none".into());
    let hub = plugin_servers::delivery_hub(&paths.hub_config);
    let plugins: Vec<String> = plugins::list(&paths.plugins())
        .iter()
        .map(|p| {
            format!(
                "{}:{}:{}",
                p.name,
                plugin_servers::delivery_fingerprint(&p.dir, hub.as_ref()),
                p.cursor_dir.is_some()
            )
        })
        .collect();
    let cursor_skills: Vec<String> = cursor_skills_dir(paths)
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut cursor_skills = cursor_skills;
    cursor_skills.sort();
    // À l'ancien emplacement, l'empreinte reste celle que MemoryPilot calcule : sans révision.
    let wiring = if previous_wiring() {
        String::new()
    } else {
        format!("wiring={}|", WIRING_REVISION)
    };
    let subagents_fp = if previous_wiring() {
        String::new()
    } else {
        let items: Vec<String> = subagents::list(&paths.agents)
            .into_iter()
            .map(|sub| format!("{}:{}", sub.file_name, sha256_hex(sub.raw.as_bytes())))
            .collect();
        if items.is_empty() {
            String::new()
        } else {
            format!("|subagents={}", items.join(","))
        }
    };
    let text = format!(
        "v{}|{}{}|cursor_rule={}|{}|{}|{}|cursor_skills={}|{}|{}|{}|{}|{}",
        MANIFEST_VERSION,
        wiring,
        tools.join(","),
        CURSOR_RULE_FROM_AGENTS_MD,
        rules,
        list_skills(paths)
            .iter()
            .map(|(_, dir)| dir.display().to_string())
            .collect::<Vec<_>>()
            .join("/"),
        plugins.join("/"),
        cursor_skills.join("/"),
        paths.agents.display(),
        paths.claude.display(),
        paths.codex.display(),
        paths.gemini.display(),
        paths.opencode.display()
    ) + &enforced_fingerprint(paths)
        + &subagents_fp;
    sha256_hex(text.as_bytes())
}

/// Dossier de configuration utilisateur de Devin (Devin CLI et Devin Desktop, ex-Windsurf).
fn devin_config(paths: &Paths) -> PathBuf {
    paths.home.join(".config").join("devin")
}

/// Fichier de réglages utilisateur de Claude Code.
fn claude_settings(paths: &Paths) -> PathBuf {
    paths.claude.join("settings.json")
}

/// Les réglages imposés ne sont posés que depuis un dossier que McpHub tient seul : à l'ancien
/// emplacement, MemoryPilot relit le manifeste et n'y connaît pas ces entrées.
fn enforced_available() -> bool {
    layout::location() != layout::Location::Legacy
}

/// Le branchement d'avant `WIRING_REVISION` (règles de Gemini CLI par import, rien pour
/// Devin, skills d'un plugin à variante Cursor non liés) est gardé tant que le dossier est à
/// l'ancien emplacement : MemoryPilot (4.19 et avant) y resynchronise le même manifeste avec ce
/// branchement-là, et les deux se déferaient l'un l'autre à chaque session. Même règle que pour
/// les réglages imposés : le nouveau branchement ne vaut que dans un dossier que McpHub tient
/// seul, après `agents move`.
fn previous_wiring() -> bool {
    !enforced_available()
}

/// Les règles `deny` du fichier source qui valent pour Claude Code : celles qu'il branche,
/// sans doublon. Les autres sont rendues avec la raison de leur mise à l'écart.
fn wanted_deny(source: &enforced::Source) -> (Vec<String>, Vec<String>) {
    let mut wanted: Vec<String> = Vec::new();
    let mut refused = Vec::new();
    for rule in &source.claude_deny {
        if let Err(reason) = enforced::check_rule(rule) {
            refused.push(reason);
        } else if !wanted.contains(rule) {
            wanted.push(rule.clone());
        }
    }
    (wanted, refused)
}

/// Fichier de configuration utilisateur de Codex.
fn codex_config(paths: &Paths) -> PathBuf {
    paths.codex.join(codex::CONFIG_FILE)
}

/// Les réglages du fichier source qui valent pour Codex, sans doublon. Les autres sont
/// rendus avec la raison de leur mise à l'écart.
fn wanted_codex(source: &enforced::Source) -> (Vec<codex::Setting>, Vec<String>) {
    let mut wanted: Vec<codex::Setting> = Vec::new();
    let mut refused = Vec::new();
    for setting in &source.codex {
        if let Err(reason) = setting.check() {
            refused.push(reason);
        } else if !wanted.contains(setting) {
            wanted.push(setting.clone());
        }
    }
    (wanted, refused)
}

/// Part de l'empreinte qui vient des réglages imposés : le fichier source. Vide sans lui :
/// l'empreinte d'un dossier qui n'en a pas ne change pas.
fn enforced_fingerprint(paths: &Paths) -> String {
    match std::fs::read(enforced::source_path(&paths.agents)) {
        Ok(source) => format!("|enforced={}", sha256_hex(&source)),
        Err(_) => String::new(),
    }
}

/// Un réglage du fichier source manque-t-il au fichier de son client (retiré à la main,
/// fichier remplacé, serveur ajouté depuis) ? L'empreinte ne le voit pas : la synchronisation
/// le repose. Faux sans fichier source, et quand le fichier du client est illisible.
fn enforced_drift(paths: &Paths, tools: &[String]) -> bool {
    if !enforced::source_path(&paths.agents).is_file() || !enforced_available() {
        return false;
    }
    let Ok(source) = enforced::read_source(&paths.agents) else {
        return false;
    };
    let wired = |id: &str| tools.iter().any(|tool| tool == id);
    (wired("claude") && deny_drift(paths, &source))
        || (wired("codex") && codex_drift(paths, &source))
}

fn deny_drift(paths: &Paths, source: &enforced::Source) -> bool {
    let (wanted, _) = wanted_deny(source);
    if wanted.is_empty() {
        return false;
    }
    match enforced::read_settings(&claude_settings(paths)) {
        Ok(found) => {
            let present = found.map(|(_, rules)| rules).unwrap_or_default();
            wanted.iter().any(|rule| !present.contains(rule))
        }
        Err(_) => false,
    }
}

/// Un serveur, un outil ou un plugin que le fichier de Codex décrit n'y est-il pas coupé ?
/// Ce que le fichier ne décrit pas n'est pas un écart : il n'y a rien à y écrire.
fn codex_drift(paths: &Paths, source: &enforced::Source) -> bool {
    let (wanted, _) = wanted_codex(source);
    if wanted.is_empty() {
        return false;
    }
    match codex::read_config(&codex_config(paths)) {
        Ok(Some(text)) => wanted
            .iter()
            .any(|setting| codex::find(&text, setting) == Ok(codex::Found::Off)),
        _ => false,
    }
}

/// Ce qu'une entrée du manifeste a posé chez un outil y est-il encore, tel que McpHub l'a
/// posé : le lien vers sa cible, le texte de l'import, le bloc ou le fichier généré inchangé,
/// la valeur dans son tableau JSON ? Lecture seule, quelques appels système par entrée.
///
/// Pour un plugin de Claude Code, seule sa copie sans serveurs est regardée : son installation
/// ne l'est pas (le réinstaller à chaque passe relancerait `claude plugin install` toutes les
/// deux minutes contre un utilisateur qui l'a retiré). Toujours vrai pour les réglages imposés,
/// que `enforced_drift` suit.
fn in_place(entry: &Entry) -> bool {
    // Un fichier présent que McpHub ne peut pas lire (autre encodage, droits) n'est pas un
    // écart : rien ne dit que ce qu'il y a posé manque, et il n'y écrit pas.
    let text = match entry {
        Entry::Import { path, .. } | Entry::Block { path, .. } | Entry::JsonArray { path, .. } => {
            match read_existing(path) {
                Ok(Some(text)) => text,
                Ok(None) => return false,
                Err(()) => return true,
            }
        }
        _ => String::new(),
    };
    match entry {
        Entry::Link { path, target, .. } => {
            std::fs::read_link(path).is_ok_and(|written| written == *target)
                || same_target(path, target)
        }
        Entry::Import { text: import, .. } => text.contains(import.as_str()),
        Entry::Block { sha256, .. } => find_block(&text)
            .is_some_and(|(start, end)| sha256_hex(&text.as_bytes()[start..end]) == *sha256),
        Entry::File { path, sha256, .. } | Entry::SubagentFile { path, sha256, .. } => {
            std::fs::read(path).is_ok_and(|bytes| sha256_hex(&bytes) == *sha256)
        }
        // Un fichier qui n'est pas du JSON en ce moment (une édition en cours) n'est pas un
        // écart : `ensure` n'y écrirait rien et l'entrée serait perdue.
        Entry::JsonArray { key, value, .. } => {
            serde_json::from_str::<Value>(&text).map_or(true, |config| {
                config[key.as_str()]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(value)))
            })
        }
        // La copie sans serveurs est à McpHub, pas à Claude Code : effacée, elle est refaite.
        Entry::ClaudePlugin { path, sha256, .. } => plugin_servers::delivery_in_place(path, sha256),
        Entry::DenyRule { .. } | Entry::CodexSetting { .. } => true,
    }
}

/// Le texte de `path`, `None` quand il n'existe pas. Une erreur quand il existe sans pouvoir
/// être lu comme du texte (autre encodage, droits) : le prendre pour un fichier vide le
/// ferait réécrire sans son contenu.
fn read_existing(path: &Path) -> Result<Option<String>, ()> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// Une destination notée au manifeste a-t-elle disparu ou changé (outil réinstallé,
/// configuration restaurée, suppression à la main) ? L'empreinte, qui ne lit que les sources,
/// ne le voit pas. `reconcile` remet alors ce qui manque et laisse ce que quelqu'un d'autre a
/// modifié, qu'il dit au compte rendu et retire du manifeste : la passe suivante est de
/// nouveau à vide.
fn wiring_drift(entries: &[Entry]) -> bool {
    entries.iter().any(|entry| !in_place(entry))
}

fn load_manifest(paths: &Paths) -> Result<Option<Manifest>, String> {
    match std::fs::read_to_string(paths.manifest()) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{}: {}", paths.manifest().display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {}", paths.manifest().display(), e)),
    }
}

/// Fichier temporaire d'une écriture atomique de `path`, propre à ce processus. MemoryPilot
/// écrit les mêmes fichiers en passant par `<fichier>.mp-tmp` : avec ce nom-là, deux
/// synchronisations simultanées se disputeraient le même fichier temporaire.
pub(super) fn temp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    path.with_file_name(format!("{}.mcphub-tmp-{}", name, std::process::id()))
}

/// Écriture atomique, sautée quand le contenu est déjà là.
pub(super) fn write_if_changed(path: &Path, content: &str) -> Result<bool, String> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
    }
    let tmp = temp_sibling(path);
    std::fs::write(&tmp, content).map_err(|e| format!("{}: {}", tmp.display(), e))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {}", path.display(), e));
    }
    Ok(true)
}

/// Réécrit `agents/catalog.json` quand son contenu change (voir catalog.rs).
fn write_catalog(paths: &Paths, tools: &[String]) -> Result<bool, String> {
    let ctx = catalog::Ctx {
        home: &paths.home,
        agents: &paths.agents,
        claude: &paths.claude,
        tools,
        beside_memorypilot: previous_wiring(),
    };
    write_if_changed(&paths.agents.join("catalog.json"), &ctx.render())
}

fn save_manifest(paths: &Paths, manifest: &Manifest) -> Result<bool, String> {
    let rendered = serde_json::to_string_pretty(manifest).map_err(|e| e.to_string())? + "\n";
    write_if_changed(&paths.manifest(), &rendered)
}

fn same_target(link: &Path, target: &Path) -> bool {
    match std::fs::read_link(link) {
        Ok(points_to) if points_to == target => true,
        Ok(_) => match (link.canonicalize(), target.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        },
        Err(_) => false,
    }
}

/// La cible écrite du lien `link` est-elle dans `folder` ? Le dossier qui la contient est
/// résolu (`..`, `/var` contre `/private/var`), pas la cible elle-même : ce vers quoi elle
/// mène à son tour ne compte pas.
fn points_into(link: &Path, folder: &Path) -> bool {
    let Ok(written) = std::fs::read_link(link) else {
        return false;
    };
    let target = link.parent().unwrap_or(link).join(written);
    let resolved = match (
        target.parent().and_then(|dir| dir.canonicalize().ok()),
        target.file_name(),
    ) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => target,
    };
    let folder = folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf());
    resolved.starts_with(folder)
}

/// Le fichier où écrire pour `path` : lui-même, ou celui qu'il désigne quand c'est un lien
/// symbolique (une écriture atomique sur le lien le remplacerait par un fichier ordinaire).
/// `None` pour un lien qui ne mène nulle part.
fn written_through(path: &Path) -> Option<PathBuf> {
    if link::is_link(path) {
        path.canonicalize().ok()
    } else {
        Some(path.to_path_buf())
    }
}

/// Ajoute `text` après le contenu existant, séparé par une ligne vide.
fn append_text(content: &str, text: &str) -> String {
    if content.is_empty() {
        text.to_string()
    } else if content.ends_with("\n\n") {
        format!("{}{}", content, text)
    } else if content.ends_with('\n') {
        format!("{}\n{}", content, text)
    } else {
        format!("{}\n\n{}", content, text)
    }
}

/// Retire `start..end` et la ligne vide que `append_text` avait mise devant.
fn remove_span(content: &str, start: usize, end: usize) -> String {
    let before = &content[..start];
    let after = &content[end..];
    if after.trim().is_empty() {
        let kept = before.trim_end_matches('\n');
        if kept.is_empty() {
            String::new()
        } else {
            format!("{}\n", kept)
        }
    } else if before.ends_with("\n\n") && after.starts_with('\n') {
        format!("{}{}", before, &after[1..])
    } else {
        format!("{}{}", before, after)
    }
}

/// Plage d'octets du bloc généré (marqueurs compris, avec le saut de ligne après le marqueur de fin).
fn find_block(content: &str) -> Option<(usize, usize)> {
    let start = content.find(BLOCK_BEGIN)?;
    let end_marker = start + content[start..].find(BLOCK_END)?;
    let mut end = end_marker + BLOCK_END.len();
    if content[end..].starts_with('\n') {
        end += 1;
    }
    Some((start, end))
}

/// Le bloc généré depuis les règles ; `source` est leur fichier, tel qu'il est montré.
fn render_block(rules: &str, source: &str) -> String {
    let mut body = rules.to_string();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    format!(
        "{}\n<!-- Generated from {} by MemoryPilot: edit that file, not this block. -->\n{}{}\n",
        BLOCK_BEGIN, source, body, BLOCK_END
    )
}

fn render_cursor_rule(rules: &str, source: &str) -> String {
    format!(
        "---\ndescription: Personal rules from {} (generated by MemoryPilot, edit that file instead)\nglobs:\nalwaysApply: true\n---\n{}",
        source, rules
    )
}

/// Les règles en copie générée, pour un outil qui lit un dossier de règles et à qui McpHub ne
/// peut pas lier le fichier (Cline et Roo Code sous Windows).
fn render_rules_copy(rules: &str, source: &str) -> String {
    format!(
        "<!-- Generated from {} by McpHub: edit that file, not this copy. -->\n\n{}",
        source, rules
    )
}

/// Le fichier généré en entier chez `tool` : la règle de Cursor, ou la copie des règles.
fn render_generated(tool: &str, rules: &str, source: &str) -> String {
    if tool == "cursor" {
        render_cursor_rule(rules, source)
    } else {
        render_rules_copy(rules, source)
    }
}

fn import_text(rules: &Path) -> String {
    format!("{}\n@{}\n", IMPORT_MARKER, rules.display())
}

/// Le fichier de l'outil où ses règles sont écrites (import, bloc, fichier généré, valeur
/// JSON ou lien, selon l'outil). `None` pour un identifiant inconnu.
fn rules_file(paths: &Paths, tool: &str) -> Option<PathBuf> {
    let home = &paths.home;
    Some(match tool {
        "claude" => paths.claude.join("CLAUDE.md"),
        "cursor" => home.join(".cursor/rules/agents.mdc"),
        "codex" => paths.codex.join("AGENTS.md"),
        "gemini" => paths.gemini.join("GEMINI.md"),
        "copilot" => home.join(".copilot/copilot-instructions.md"),
        "windsurf" => devin_config(paths).join("AGENTS.md"),
        "opencode" => paths.opencode.join("opencode.json"),
        "cline" => home.join("Documents/Cline/Rules").join(LINKED_RULE_NAME),
        "roo" => home.join(".roo/rules").join(LINKED_RULE_NAME),
        _ => return None,
    })
}

/// Si un outil a besoin des liens dans `~/.agents/skills`. Cursor lit `~/.claude/skills` et
/// importe aussi les plugins de Claude Code (« Include third-party Plugins, Skills, and other
/// configs », actif par défaut et nécessaire à ses plugins locaux) : avec Claude Code branché,
/// un second jeu montrerait tout en double dans Cursor.
fn shared_skills_needed(tools: &[String]) -> bool {
    let has_claude = tools.iter().any(|t| t == "claude");
    tools
        .iter()
        .any(|t| t != "claude" && !(has_claude && t == "cursor"))
}

/// Les skills d'un plugin sont-ils liés dans `~/.agents/skills` ? Chaque lecteur de ce dossier
/// est compté pour lui-même :
/// - un outil autre que Claude Code et Cursor ne lit que ce dossier : il les reçoit toujours,
///   que le plugin ait ou non une variante Cursor (`has_variant`) ;
/// - Cursor seul les y reçoit quand le plugin n'a pas de variante. Avec une variante, ou avec
///   Claude Code dont il importe le plugin, il a déjà ces skills : rien n'est lié pour lui.
///
/// Cursor lit aussi ce dossier : dès qu'un autre outil y reçoit les skills d'un plugin que
/// Cursor a déjà, Cursor les liste deux fois (voir `plugin_skills_twice`). Un doublon se voit,
/// une absence non : la livraison passe avant.
///
/// `legacy` : le branchement d'avant, où la variante Cursor d'un plugin privait tous les
/// outils de ses skills (voir `previous_wiring`).
fn plugin_skills_shared(tools: &[String], has_variant: bool, legacy: bool) -> bool {
    let has = |id: &str| tools.iter().any(|t| t == id);
    let others = tools.iter().any(|t| t != "claude" && t != "cursor");
    let cursor_alone = has("cursor") && !has("claude");
    if legacy {
        return !has_variant && (others || cursor_alone);
    }
    others || (cursor_alone && !has_variant)
}

/// Cursor liste-t-il deux fois les skills d'un plugin : liés dans `~/.agents/skills` pour un
/// autre outil, alors qu'il les a déjà par le plugin de Claude Code ou par sa variante ?
fn plugin_skills_twice(tools: &[String], has_variant: bool, legacy: bool) -> bool {
    let has = |id: &str| tools.iter().any(|t| t == id);
    has("cursor")
        && (has("claude") || has_variant)
        && plugin_skills_shared(tools, has_variant, legacy)
}

/// Ce que doit être le branchement des outils donnés.
fn desired(paths: &Paths, tools: &[String]) -> Vec<Entry> {
    let has = |id: &str| tools.iter().any(|t| t == id);
    let legacy = previous_wiring();
    let rules_path = paths.rules();
    let rules_shown = display(paths, &rules_path);
    let rules = std::fs::read_to_string(&rules_path).ok();
    let skills = list_skills(paths);
    let mut out = Vec::new();
    let skill_links = |out: &mut Vec<Entry>, tool: &str, links: PathBuf| {
        for (name, dir) in &skills {
            out.push(Entry::Link {
                tool: tool.into(),
                path: links.join(name),
                target: dir.clone(),
                adopted: false,
            });
        }
    };
    if has("claude") {
        if rules.is_some() {
            out.push(Entry::Import {
                tool: "claude".into(),
                path: paths.claude.join("CLAUDE.md"),
                text: import_text(&rules_path),
                created_file: false,
            });
        }
        skill_links(&mut out, "claude", paths.claude.join("skills"));
    }
    if shared_skills_needed(tools) {
        skill_links(
            &mut out,
            SHARED_SKILLS,
            paths.home.join(".agents").join("skills"),
        );
    }
    let only_cursor_reads_shared = tools.iter().all(|t| t == "claude" || t == "cursor");
    if let Some(cursor_skills) =
        cursor_skills_dir(paths).filter(|_| has("cursor") && only_cursor_reads_shared)
    {
        // Cursor lit aussi ~/.cursor/skills : un skill déjà là serait vu deux fois, il n'a donc
        // pas de second lien dans ~/.agents/skills. Gardé quand un autre outil lit
        // ~/.agents/skills : il ne doit pas perdre le skill.
        out.retain(|e| match e {
            Entry::Link { tool, path, .. } if tool == SHARED_SKILLS => {
                path.file_name().is_none_or(|name| {
                    let slot = cursor_skills.join(name);
                    // Reconciliation removes the previous adapter in this same pass.
                    std::fs::symlink_metadata(&slot).is_err()
                        || points_into(&slot, &paths.plugins().join(plugin_servers::DELIVERED_DIR))
                })
            }
            _ => true,
        });
    }
    let hub = plugin_servers::delivery_hub(&paths.hub_config);
    for plugin in plugins::list(&paths.plugins()) {
        if has("claude") {
            out.push(Entry::ClaudePlugin {
                tool: "claude".into(),
                sha256: plugin_servers::delivery_fingerprint(&plugin.dir, hub.as_ref()),
                path: plugin.dir.clone(),
                name: plugin.name.clone(),
            });
        }
        // Cursor Agent can run without the IDE's Claude plugin importer. Deliver
        // only Hub adapters, never the originals or an extra MCP registration.
        let relayed = plugin_servers::relayed(&plugin.dir, hub.as_ref());
        let delivered = paths
            .plugins()
            .join(plugin_servers::DELIVERED_DIR)
            .join(plugin.dir.file_name().unwrap_or_default());
        if has("cursor") && relayed {
            let links = paths.home.join(".cursor/skills");
            if std::fs::symlink_metadata(&links).is_err() || cursor_skills_dir(paths).is_some() {
                let sources = plugin.cursor_dir.iter().chain(std::iter::once(&plugin.dir));
                for source in sources {
                    for dir in list_plugin_skills(source) {
                        let Some(name) = dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|n| super::relay::valid_id(n))
                        else {
                            continue;
                        };
                        let path = links.join(name);
                        if skills
                            .iter()
                            .any(|(known, _)| known.eq_ignore_ascii_case(name))
                            || out.iter().any(|e| e.path() == path)
                        {
                            continue;
                        }
                        let target = if source == &plugin.dir {
                            delivered.join("skills").join(name)
                        } else {
                            delivered
                                .join(plugins::CURSOR_DIR)
                                .join("skills")
                                .join(name)
                        };
                        out.push(Entry::Link {
                            tool: "cursor".into(),
                            path,
                            target,
                            adopted: false,
                        });
                    }
                }
            }
        }
        if let Some(cursor_dir) = plugin
            .cursor_dir
            .as_ref()
            .filter(|_| has("cursor") && !has("claude"))
        {
            out.push(Entry::Link {
                tool: "cursor".into(),
                path: paths.home.join(".cursor/plugins/local").join(&plugin.name),
                target: if relayed {
                    delivered.join(plugins::CURSOR_DIR)
                } else {
                    cursor_dir.clone()
                },
                adopted: false,
            });
        }
        if !relayed && plugin_skills_shared(tools, plugin.cursor_dir.is_some(), legacy) {
            for dir in list_plugin_skills(&plugin.dir) {
                let name = dir.file_name().unwrap_or_default().to_os_string();
                out.push(Entry::Link {
                    tool: SHARED_SKILLS.into(),
                    path: paths.home.join(".agents/skills").join(name),
                    target: dir,
                    adopted: false,
                });
            }
        }
    }
    if !legacy {
        for sub in subagents::list(&paths.agents) {
            if has("claude") {
                let rendered = subagents::render_for_tool(&sub, "claude");
                out.push(Entry::SubagentFile {
                    tool: "claude".into(),
                    path: paths.claude.join("agents").join(&sub.file_name),
                    name: sub.name.clone(),
                    sha256: sha256_hex(rendered.as_bytes()),
                });
            }
            if has("cursor") {
                let rendered = subagents::render_for_tool(&sub, "cursor");
                out.push(Entry::SubagentFile {
                    tool: "cursor".into(),
                    path: paths.home.join(".cursor/agents").join(&sub.file_name),
                    name: sub.name.clone(),
                    sha256: sha256_hex(rendered.as_bytes()),
                });
            }
        }
    }
    let Some(rules) = rules else {
        return out;
    };
    if has("cursor") && CURSOR_RULE_FROM_AGENTS_MD {
        out.push(Entry::File {
            tool: "cursor".into(),
            path: paths.home.join(".cursor/rules/agents.mdc"),
            sha256: sha256_hex(render_cursor_rule(&rules, &rules_shown).as_bytes()),
        });
    }
    let block_sha = sha256_hex(render_block(&rules, &rules_shown).as_bytes());
    if has("codex") {
        out.push(Entry::Block {
            tool: "codex".into(),
            path: paths.codex.join("AGENTS.md"),
            sha256: block_sha.clone(),
            created_file: false,
        });
    }
    if has("gemini") && legacy {
        out.push(Entry::Import {
            tool: "gemini".into(),
            path: paths.gemini.join("GEMINI.md"),
            text: import_text(&rules_path),
            created_file: false,
        });
    } else if has("gemini") {
        // En bloc, pas par import : Gemini CLI refuse un `@chemin` qui sort de la racine du
        // fichier qui importe (`~/.gemini` pour ce GEMINI.md, liens résolus), et le dossier
        // des agents est ailleurs. Source : `validateImportPath` dans
        // packages/core/src/utils/memoryImportProcessor.ts de google-gemini/gemini-cli
        // (v0.72.0). L'import noté par une version précédente est retiré par `reconcile`.
        out.push(Entry::Block {
            tool: "gemini".into(),
            path: paths.gemini.join("GEMINI.md"),
            sha256: block_sha.clone(),
            created_file: false,
        });
    }
    if has("copilot") {
        out.push(Entry::Block {
            tool: "copilot".into(),
            path: paths.home.join(".copilot/copilot-instructions.md"),
            sha256: block_sha.clone(),
            created_file: false,
        });
    }
    if has("windsurf") && !legacy {
        // Règles globales de Devin : « placing an AGENTS.md file in your user config
        // directory », `~/.config/devin/AGENTS.md` sous macOS et Linux.
        // Source : docs.devin.ai/cli/extensibility/rules, « Global Rules ».
        out.push(Entry::Block {
            tool: "windsurf".into(),
            path: devin_config(paths).join("AGENTS.md"),
            sha256: block_sha,
            created_file: false,
        });
    }
    if has("opencode") {
        out.push(Entry::JsonArray {
            tool: "opencode".into(),
            path: paths.opencode.join("opencode.json"),
            key: "instructions".into(),
            value: rules_path.display().to_string(),
            created_file: false,
        });
    }
    for (tool, dir) in [
        ("cline", paths.home.join("Documents/Cline/Rules")),
        ("roo", paths.home.join(".roo/rules")),
    ] {
        if !has(tool) {
            continue;
        }
        let path = dir.join(LINKED_RULE_NAME);
        // Là où un fichier ne se lie pas (Windows), l'outil reçoit une copie générée.
        out.push(if link::FILE_LINKS {
            Entry::Link {
                tool: tool.into(),
                path,
                target: rules_path.clone(),
                adopted: false,
            }
        } else {
            Entry::File {
                tool: tool.into(),
                sha256: sha256_hex(render_generated(tool, &rules, &rules_shown).as_bytes()),
                path,
            }
        });
    }
    out
}

/// Dossiers de skills d'un plugin (`skills/<nom>/SKILL.md`), triés.
fn list_plugin_skills(plugin: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(plugin.join("skills"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("SKILL.md").is_file())
        .collect();
    dirs.sort();
    dirs
}

fn same_slot(a: &Entry, b: &Entry) -> bool {
    if let (
        Entry::Link {
            target: left,
            adopted: false,
            ..
        },
        Entry::Link {
            target: right,
            adopted: false,
            ..
        },
    ) = (a, b)
    {
        return a.path() == b.path() && left == right;
    }
    if let (Entry::ClaudePlugin { name: a_name, .. }, Entry::ClaudePlugin { name: b_name, .. }) =
        (a, b)
    {
        // Un plugin renommé est un autre plugin pour Claude Code : l'ancien est désinstallé.
        return a_name == b_name && a.path() == b.path();
    }
    if let (Entry::DenyRule { value: a_value, .. }, Entry::DenyRule { value: b_value, .. }) = (a, b)
    {
        return a_value == b_value && a.path() == b.path();
    }
    if let (
        Entry::CodexSetting {
            setting: a_setting, ..
        },
        Entry::CodexSetting {
            setting: b_setting, ..
        },
    ) = (a, b)
    {
        return a_setting == b_setting && a.path() == b.path();
    }
    std::mem::discriminant(a) == std::mem::discriminant(b) && a.path() == b.path()
}

/// `~/.cursor/skills` quand c'est un vrai dossier à lui. `None` quand il manque ou mène dans
/// le dossier des agents (ses entrées sont alors les nôtres, pas celles de Cursor : ni à
/// nettoyer, ni à compter comme des noms pris).
fn cursor_skills_dir(paths: &Paths) -> Option<PathBuf> {
    let dir = paths.home.join(".cursor/skills");
    let real = dir.canonicalize().ok()?;
    let agents = paths
        .agents
        .canonicalize()
        .unwrap_or_else(|_| paths.agents.clone());
    (!link::is_link(&dir) && !real.starts_with(&agents)).then_some(dir)
}

impl Ctx<'_> {
    fn did(&mut self, what: String) {
        self.report.done.push(if self.dry_run {
            format!("would {}", what)
        } else {
            what
        });
    }

    fn skip(&mut self, what: String) {
        self.report.skipped.push(what);
    }

    fn fail(&mut self, what: String) {
        self.report.errors.push(what);
    }

    fn write(&mut self, path: &Path, content: &str, what: String) -> bool {
        if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
            return true;
        }
        if self.dry_run {
            self.did(what);
            return true;
        }
        match write_if_changed(path, content) {
            Ok(changed) => {
                if changed {
                    self.did(what);
                }
                true
            }
            Err(e) => {
                self.fail(e);
                false
            }
        }
    }

    fn remove_file(&mut self, path: &Path, what: String) {
        if self.dry_run {
            self.did(what);
            return;
        }
        match std::fs::remove_file(path) {
            Ok(()) => self.did(what),
            Err(e) => self.fail(format!("{}: {}", path.display(), e)),
        }
    }

    /// Retire le lien `path` (lien symbolique ou jonction), jamais ce vers quoi il mène.
    fn remove_link(&mut self, path: &Path, what: String) {
        if self.dry_run {
            self.did(what);
            return;
        }
        match link::remove(path) {
            Ok(()) => self.did(what),
            Err(e) => self.fail(format!("{}: {}", path.display(), e)),
        }
    }

    /// Le texte du fichier `path` où `ensure` va écrire (`Some(None)` : il n'existe pas). `None`
    /// quand il existe sans pouvoir être lu : il est laissé tel quel, et le compte rendu le dit.
    fn read_or_skip(&mut self, path: &Path, shown: &str) -> Option<Option<String>> {
        match read_existing(path) {
            Ok(existing) => Some(existing),
            Err(()) => {
                self.skip(format!("{} cannot be read as text: not modified", shown));
                None
            }
        }
    }

    /// Réalise une entrée voulue. Rend ce que le manifeste doit noter, ou None quand
    /// l'emplacement appartient à quelqu'un d'autre.
    fn ensure(&mut self, want: Entry, old: Option<&Entry>) -> Option<Entry> {
        let shown = display(self.paths, want.path());
        match want {
            Entry::Link {
                tool, path, target, ..
            } => {
                if std::fs::symlink_metadata(&path).is_ok() {
                    if same_target(&path, &target) {
                        let adopted = match old {
                            Some(Entry::Link { adopted, .. }) => *adopted,
                            _ => true,
                        };
                        return Some(Entry::Link {
                            tool,
                            path,
                            target,
                            adopted,
                        });
                    }
                    self.skip(format!("{} (name already taken)", shown));
                    return None;
                }
                if !self.dry_run {
                    if let Some(parent) = path.parent() {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            self.fail(format!("{}: {}", parent.display(), e));
                            return None;
                        }
                    }
                    if let Err(e) = link::create(&target, &path) {
                        self.fail(format!("{}: {}", path.display(), e));
                        return None;
                    }
                }
                self.did(format!("link {}", shown));
                Some(Entry::Link {
                    tool,
                    path,
                    target,
                    adopted: false,
                })
            }
            Entry::Import {
                tool, path, text, ..
            } => {
                if link::is_link(&path) {
                    self.skip(format!(
                        "{} is a symbolic link: not modified (Claude Cowork ignores a linked CLAUDE.md). Add this line to the real file yourself: {}",
                        shown,
                        text.lines().nth(1).unwrap_or_default()
                    ));
                    return None;
                }
                let Some(existing) = self.read_or_skip(&path, &shown) else {
                    return old.cloned();
                };
                let created_before = matches!(
                    old,
                    Some(Entry::Import {
                        created_file: true,
                        ..
                    })
                );
                let content = existing.clone().unwrap_or_default();
                if content.contains(&text) {
                    return Some(Entry::Import {
                        tool,
                        path,
                        text,
                        created_file: created_before,
                    });
                }
                let import_line = text.lines().nth(1).unwrap_or_default().to_string();
                if content.lines().any(|line| line.trim() == import_line) {
                    // L'utilisateur l'importe déjà : c'est à lui, rien n'est noté.
                    return None;
                }
                let updated = append_text(&content, &text);
                let ok = self.write(&path, &updated, format!("import rules in {}", shown));
                ok.then_some(Entry::Import {
                    tool,
                    path,
                    text,
                    created_file: created_before || existing.is_none(),
                })
            }
            Entry::Block {
                tool, path, sha256, ..
            } => {
                let Some(real) = written_through(&path) else {
                    self.skip(format!(
                        "{} is a symbolic link to a missing file: not modified",
                        shown
                    ));
                    return None;
                };
                let rules = std::fs::read_to_string(self.paths.rules()).unwrap_or_default();
                let block = render_block(&rules, &display(self.paths, &self.paths.rules()));
                let Some(existing) = self.read_or_skip(&path, &shown) else {
                    return old.cloned();
                };
                let created_before = matches!(
                    old,
                    Some(Entry::Block {
                        created_file: true,
                        ..
                    })
                );
                let content = existing.clone().unwrap_or_default();
                let updated = match find_block(&content) {
                    Some((start, end)) => {
                        let current = &content[start..end];
                        if current == block {
                            return Some(Entry::Block {
                                tool,
                                path,
                                sha256,
                                created_file: created_before,
                            });
                        }
                        let ours = matches!(old, Some(Entry::Block { sha256: old_sha, .. }) if *old_sha == sha256_hex(current.as_bytes()));
                        if !ours {
                            self.skip(format!(
                                "{}: MemoryPilot block edited by hand, not regenerated",
                                shown
                            ));
                            return None;
                        }
                        format!("{}{}{}", &content[..start], block, &content[end..])
                    }
                    None => append_text(&content, &block),
                };
                let ok = self.write(&real, &updated, format!("write rules block in {}", shown));
                ok.then_some(Entry::Block {
                    tool,
                    path,
                    sha256,
                    created_file: created_before || existing.is_none(),
                })
            }
            Entry::File { tool, path, sha256 } => {
                let rules = std::fs::read_to_string(self.paths.rules()).unwrap_or_default();
                let wanted =
                    render_generated(&tool, &rules, &display(self.paths, &self.paths.rules()));
                if let Ok(current) = std::fs::read_to_string(&path) {
                    if current == wanted {
                        return Some(Entry::File { tool, path, sha256 });
                    }
                    let ours = matches!(old, Some(Entry::File { sha256: old_sha, .. }) if *old_sha == sha256_hex(current.as_bytes()));
                    if !ours {
                        self.skip(format!("{} (file already exists or edited by hand)", shown));
                        return None;
                    }
                } else if path.exists() || link::is_link(&path) {
                    self.skip(format!("{} (cannot be read)", shown));
                    return None;
                }
                let ok = self.write(&path, &wanted, format!("generate {}", shown));
                ok.then_some(Entry::File { tool, path, sha256 })
            }
            Entry::SubagentFile {
                tool,
                path,
                name,
                sha256,
            } => {
                let sub = subagents::find(&self.paths.agents, &name)?;
                let wanted = subagents::render_for_tool(&sub, &tool);
                if let Ok(current) = std::fs::read_to_string(&path) {
                    if current == wanted {
                        return Some(Entry::SubagentFile {
                            tool,
                            path,
                            name,
                            sha256,
                        });
                    }
                    let ours = matches!(old, Some(Entry::SubagentFile { sha256: old_sha, .. }) if *old_sha == sha256_hex(current.as_bytes()));
                    if !ours {
                        self.skip(format!("{} (file already exists or edited by hand)", shown));
                        return None;
                    }
                } else if path.exists() || link::is_link(&path) {
                    self.skip(format!("{} (cannot be read)", shown));
                    return None;
                }
                let ok = self.write(&path, &wanted, format!("generate subagent {}", shown));
                ok.then_some(Entry::SubagentFile {
                    tool,
                    path,
                    name,
                    sha256,
                })
            }
            Entry::JsonArray {
                tool,
                path,
                key,
                value,
                ..
            } => {
                let created_before = matches!(
                    old,
                    Some(Entry::JsonArray {
                        created_file: true,
                        ..
                    })
                );
                let Some(existing) = self.read_or_skip(&path, &shown) else {
                    return old.cloned();
                };
                let text = existing.clone().unwrap_or_else(|| "{}\n".to_string());
                let config = match serde_json::from_str::<Value>(&text) {
                    Ok(v) if v.is_object() => v,
                    _ => {
                        self.skip(format!(
                            "{}: not plain JSON, add \"{}\" to \"{}\" yourself",
                            shown, value, key
                        ));
                        return None;
                    }
                };
                match config.get(key.as_str()) {
                    Some(Value::Array(items))
                        if items.iter().any(|v| v.as_str() == Some(value.as_str())) =>
                    {
                        // Déjà dans la liste : à nous seulement si c'était noté avant.
                        return old.is_some().then_some(Entry::JsonArray {
                            tool,
                            path,
                            key,
                            value,
                            created_file: created_before,
                        });
                    }
                    Some(Value::Array(_)) | None => {}
                    Some(_) => {
                        self.skip(format!("{}: \"{}\" is not an array", shown, key));
                        return None;
                    }
                }
                let Some(updated) = json_array_add(&text, &key, &value) else {
                    self.skip(format!(
                        "{}: could not be edited safely, add \"{}\" to \"{}\" yourself",
                        shown, value, key
                    ));
                    return None;
                };
                let ok = self.write(&path, &updated, format!("add rules to {}", shown));
                ok.then_some(Entry::JsonArray {
                    tool,
                    path,
                    key,
                    value,
                    created_file: created_before || existing.is_none(),
                })
            }
            Entry::ClaudePlugin {
                tool,
                path,
                name,
                sha256,
            } => {
                let root = self.paths.plugins();
                let marketplace = plugins::marketplace_id(&root);
                let id = format!("{name}@{marketplace}");
                // Relue après la reprise : un serveur que le hub vient d'ajouter en fait partie.
                if !self.dry_run && !self.hand_servers_to_hub(&root, &path, &name) {
                    return old.cloned();
                }
                let market = plugins::marketplace_path(&root);
                if !self.write(
                    &market,
                    &plugins::render_marketplace(
                        &root,
                        plugin_servers::delivery_hub(&self.paths.hub_config).as_ref(),
                    ),
                    format!("generate {}", display(self.paths, &market)),
                ) {
                    return None;
                }
                let claude = self.paths.claude.clone();
                let home = self.paths.home.clone();
                if !plugins::marketplace_known(&claude, marketplace) {
                    if self.dry_run {
                        self.did(format!(
                            "add marketplace {} to Claude Code",
                            marketplace
                        ));
                    } else if let Err(e) = plugins::claude_cli(
                        &home,
                        &["plugin", "marketplace", "add", &root.to_string_lossy()],
                    ) {
                        self.fail(e);
                        return old.cloned();
                    } else {
                        self.did(format!(
                            "add marketplace {} to Claude Code",
                            marketplace
                        ));
                    }
                }
                let installed = plugins::plugin_installed(&claude, &id);
                let changed = !matches!(old, Some(Entry::ClaudePlugin { sha256: old_sha, .. }) if *old_sha == sha256);
                let steps: Vec<Vec<&str>> = if !installed {
                    vec![vec!["plugin", "install", &id, "--scope", "user"]]
                } else if changed {
                    vec![
                        vec!["plugin", "marketplace", "update", marketplace],
                        vec!["plugin", "update", &id, "--scope", "user", "--json"],
                    ]
                } else {
                    return Some(Entry::ClaudePlugin {
                        tool,
                        path,
                        name,
                        sha256,
                    });
                };
                let what = if installed {
                    format!("update Claude Code plugin {}", id)
                } else {
                    format!("install Claude Code plugin {}", id)
                };
                if !self.dry_run {
                    let disabled = plugins::plugin_disabled(&claude, &id);
                    let mut refreshed = false;
                    for step in &steps {
                        match plugins::claude_cli_output(&home, step) {
                            Ok(out) => refreshed |= plugins::update_was_noop(&out),
                            Err(e) => {
                                self.fail(e);
                                // Garder l'empreinte précédente pour que la synchronisation suivante réessaie.
                                return old.cloned().filter(|_| installed);
                            }
                        }
                    }
                    // Même version, autre contenu : Claude Code garde l'ancienne copie. Le plugin
                    // est réinstallé, et laissé désactivé s'il l'était.
                    if refreshed {
                        let mut again: Vec<Vec<&str>> = vec![
                            vec!["plugin", "uninstall", &id, "--scope", "user"],
                            vec!["plugin", "install", &id, "--scope", "user"],
                        ];
                        if disabled {
                            again.push(vec!["plugin", "disable", &id, "--scope", "user"]);
                        }
                        for step in &again {
                            if let Err(e) = plugins::claude_cli(&home, step) {
                                self.fail(e);
                                return old.cloned().filter(|_| installed);
                            }
                        }
                        self.did(format!(
                            "reinstall Claude Code plugin {} (same version, new content)",
                            id
                        ));
                    }
                }
                self.did(what);
                Some(Entry::ClaudePlugin {
                    tool,
                    path,
                    name,
                    sha256,
                })
            }
            // Les réglages d'un même fichier sont posés ensemble, en une écriture : voir
            // `reconcile_deny` et `reconcile_codex`.
            Entry::DenyRule { .. } | Entry::CodexSetting { .. } => old.cloned(),
        }
    }

    /// Défait une entrée notée si elle est encore exactement la nôtre. False seulement quand un
    /// plugin de Claude Code n'a pas pu être désinstallé, ou un réglage imposé retiré du
    /// fichier de son client : l'entrée doit rester notée.
    fn remove(&mut self, entry: &Entry) -> bool {
        if let Entry::ClaudePlugin { name, path, .. } = entry {
            let removed = self.uninstall_claude_plugin(name);
            if removed && !self.dry_run {
                let folder = path.file_name().unwrap_or_default().to_string_lossy();
                plugin_servers::drop_delivered(&self.paths.plugins(), &folder);
            }
            return removed;
        }
        if let Entry::DenyRule { .. } = entry {
            return self.remove_deny(entry);
        }
        if let Entry::CodexSetting { .. } = entry {
            return self.remove_codex(entry);
        }
        self.remove_wiring(entry);
        true
    }

    /// Avant de livrer un plugin à Claude Code : ses serveurs distants sont repris par le hub
    /// (ajoutés inactifs à `config.json`), puis sa copie sans serveurs est fabriquée. Réglage
    /// éteint : la copie est retirée, le plugin est livré tel quel. Faux quand l'un des deux a
    /// échoué : le plugin n'est alors pas livré autrement qu'avant.
    fn hand_servers_to_hub(&mut self, root: &Path, dir: &Path, name: &str) -> bool {
        let hub = plugin_servers::hub(&self.paths.hub_config);
        if hub.is_some() {
            match plugin_servers::adopt(&self.paths.hub_config, dir) {
                Ok(added) if added.is_empty() => {}
                Ok(added) => self.did(format!(
                    "add to McpHub, inactive, the servers of plugin {}: {}",
                    name,
                    added.join(", ")
                )),
                Err(e) => {
                    self.fail(format!("servers of plugin {}: {}", name, e));
                    return false;
                }
            }
        }
        let hub = plugin_servers::delivery_hub(&self.paths.hub_config);
        match plugin_servers::deliver(root, dir, hub.as_ref()) {
            Ok(true) if plugin_servers::relayed(dir, hub.as_ref()) => {
                self.did(format!("route plugin {} through McpHub", name));
                true
            }
            Ok(true) if plugin_servers::takes_servers(dir, hub.as_ref()) => {
                self.did(format!(
                    "prepare plugin {} without its MCP servers (McpHub holds them)",
                    name
                ));
                true
            }
            Ok(_) => true,
            Err(e) => {
                self.fail(format!("plugin {} without its servers: {}", name, e));
                false
            }
        }
    }

    fn uninstall_claude_plugin(&mut self, name: &str) -> bool {
        let id = format!("{}@{}", name, plugins::marketplace_id(&self.paths.plugins()));
        if !plugins::plugin_installed(&self.paths.claude, &id) {
            return true;
        }
        if !self.dry_run {
            if let Err(e) = plugins::claude_cli(
                &self.paths.home,
                &["plugin", "uninstall", &id, "--scope", "user"],
            ) {
                self.fail(e);
                return false;
            }
        }
        self.did(format!("uninstall Claude Code plugin {}", id));
        true
    }

    fn remove_wiring(&mut self, entry: &Entry) {
        let shown = display(self.paths, entry.path());
        match entry {
            Entry::Link {
                path,
                target,
                adopted,
                ..
            } => {
                if !(link::is_link(path) && same_target(path, target)) {
                    return;
                }
                // Un lien adopté était là avant McpHub, fait par l'utilisateur : il reste.
                if *adopted {
                    self.skip(format!(
                        "{}: link was there before McpHub, left in place",
                        shown
                    ));
                } else {
                    self.remove_link(path, format!("unlink {}", shown));
                }
            }
            Entry::Import {
                path,
                text,
                created_file,
                ..
            } => {
                // Un fichier devenu un lien est modifié là où il est vraiment : le lien reste.
                let Some(real) = written_through(path) else {
                    return;
                };
                let Ok(content) = std::fs::read_to_string(&real) else {
                    return;
                };
                let Some(start) = content.find(text.as_str()) else {
                    return;
                };
                let updated = remove_span(&content, start, start + text.len());
                self.drop_or_write(
                    &real,
                    &updated,
                    *created_file && real == *path,
                    format!("remove rules import from {}", shown),
                );
            }
            Entry::Block {
                path,
                sha256,
                created_file,
                ..
            } => {
                let Some(real) = written_through(path) else {
                    return;
                };
                let Ok(content) = std::fs::read_to_string(&real) else {
                    return;
                };
                let Some((start, end)) = find_block(&content) else {
                    return;
                };
                if sha256_hex(&content.as_bytes()[start..end]) != *sha256 {
                    self.skip(format!(
                        "{}: MemoryPilot block edited by hand, left in place",
                        shown
                    ));
                    return;
                }
                let updated = remove_span(&content, start, end);
                self.drop_or_write(
                    &real,
                    &updated,
                    *created_file && real == *path,
                    format!("remove rules block from {}", shown),
                );
            }
            Entry::File { path, sha256, .. } | Entry::SubagentFile { path, sha256, .. } => {
                match std::fs::read(path) {
                    Ok(bytes) if sha256_hex(&bytes) == *sha256 => {
                        self.remove_file(path, format!("remove {}", shown))
                    }
                    Ok(_) => self.skip(format!("{}: edited by hand, left in place", shown)),
                    Err(_) => {}
                }
            }
            Entry::JsonArray {
                path,
                key,
                value,
                created_file,
                ..
            } => {
                let Ok(text) = std::fs::read_to_string(path) else {
                    return;
                };
                let Some(updated) = json_array_remove(&text, key, value) else {
                    return;
                };
                let left = serde_json::from_str::<Value>(&updated).ok();
                let only_ours = left
                    .as_ref()
                    .and_then(|v| v.as_object())
                    .is_some_and(|map| {
                        map.len() == 1
                            && map
                                .get(key.as_str())
                                .and_then(|v| v.as_array())
                                .is_some_and(|a| a.is_empty())
                    });
                if *created_file && only_ours {
                    self.remove_file(path, format!("remove {}", shown));
                } else {
                    self.write(path, &updated, format!("remove rules from {}", shown));
                }
            }
            Entry::ClaudePlugin { .. } | Entry::DenyRule { .. } | Entry::CodexSetting { .. } => {}
        }
    }

    /// Garde une copie du fichier de réglages avant la première modification que McpHub y fait.
    fn backup_settings(&mut self, path: &Path, real: &Path, kind: (&str, &str)) -> bool {
        match enforced::backup_settings(real, kind) {
            Ok(Some(copy)) => {
                self.did(format!(
                    "keep a copy of {} in {}",
                    display(self.paths, path),
                    display(self.paths, &copy)
                ));
                true
            }
            Ok(None) => true,
            Err(e) => {
                self.fail(e);
                false
            }
        }
    }

    /// Retire du fichier de réglages une règle `deny` notée. Une règle adoptée y était avant
    /// McpHub : elle reste. False quand le fichier n'a pas pu être modifié : l'entrée doit
    /// rester notée.
    fn remove_deny(&mut self, entry: &Entry) -> bool {
        let Entry::DenyRule {
            path,
            value,
            adopted,
            created,
            ..
        } = entry
        else {
            return true;
        };
        let shown = display(self.paths, path);
        let found = match enforced::read_settings(path) {
            Ok(Some((text, rules))) if rules.contains(value) => text,
            Ok(_) => return true,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        if *adopted {
            self.skip(format!(
                "{}: deny rule \"{}\" was there before McpHub, left in place",
                shown, value
            ));
            return true;
        }
        let removal = match enforced::deny_remove(&found, value, *created) {
            Ok(removal) => removal,
            Err(e) => {
                self.fail(format!("{} {}", shown, e));
                return false;
            }
        };
        let what = format!("remove deny rule \"{}\" from {}", value, shown);
        if removal == enforced::Removal::Absent {
            return true;
        }
        if self.dry_run {
            self.did(what);
            return true;
        }
        let real = match enforced::real_path(path) {
            Ok(real) => real,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        if !self.backup_settings(path, &real, enforced::CLAUDE_BACKUP) {
            return false;
        }
        let written = match removal {
            enforced::Removal::Text(updated) => {
                enforced::write_settings(&real, Some(&found), &updated)
            }
            _ => std::fs::remove_file(&real).map_err(|e| format!("{}: {}", real.display(), e)),
        };
        match written {
            Ok(()) => {
                self.did(what);
                true
            }
            Err(e) => {
                self.fail(e);
                false
            }
        }
    }

    /// Ajoute `rules` à `permissions.deny` du fichier de réglages `path`, dont `text` est le
    /// contenu lu (`None` : il n'existe pas, il est créé). Rend ce qu'il a fallu créer, ou
    /// `None` quand rien n'a pu être écrit.
    fn add_deny(
        &mut self,
        path: &Path,
        text: Option<&str>,
        rules: &[String],
    ) -> Option<enforced::Created> {
        let shown = display(self.paths, path);
        let edited = match text {
            Some(text) => enforced::deny_add(text, rules).map_err(|e| format!("{} {}", shown, e)),
            None => enforced::deny_new_file(rules).map(|new| (new, enforced::Created::File)),
        };
        let (updated, made) = match edited {
            Ok(edited) => edited,
            Err(e) => {
                self.fail(e);
                return None;
            }
        };
        if !self.dry_run {
            let real = match enforced::real_path(path) {
                Ok(real) => real,
                Err(e) => {
                    self.fail(e);
                    return None;
                }
            };
            if text.is_some() && !self.backup_settings(path, &real, enforced::CLAUDE_BACKUP) {
                return None;
            }
            if let Err(e) = enforced::write_settings(&real, text, &updated) {
                self.fail(e);
                return None;
            }
        }
        for rule in rules {
            self.did(format!("add deny rule \"{}\" to {}", rule, shown));
        }
        Some(made)
    }

    /// Met les réglages imposés en accord avec le fichier source, client par client. Rend les
    /// entrées à noter. Sans fichier source ni réglage noté, rien n'est lu ni écrit.
    fn reconcile_enforced(&mut self, old: &[Entry], tools: &[String]) -> Vec<Entry> {
        let source = match enforced::read_source(&self.paths.agents) {
            Ok(source) => source,
            Err(e) => {
                self.fail(e);
                return old
                    .iter()
                    .filter(|entry| {
                        matches!(entry, Entry::DenyRule { .. } | Entry::CodexSetting { .. })
                    })
                    .cloned()
                    .collect();
            }
        };
        let (mut deny, refused_deny) = wanted_deny(&source);
        let (mut settings, refused_settings) = wanted_codex(&source);
        for reason in refused_deny.into_iter().chain(refused_settings) {
            self.skip(format!("{}: {}", enforced::SOURCE_FILE, reason));
        }
        let wired = |id: &str| tools.iter().any(|tool| tool == id);
        if !wired("claude") {
            deny.clear();
        }
        if !wired("codex") {
            settings.clear();
        }
        if !(deny.is_empty() && settings.is_empty()) && !enforced_available() {
            self.skip(format!(
                "{}: enforced settings need the agents folder in the McpHub folder (McpHub agents move)",
                enforced::SOURCE_FILE
            ));
            deny.clear();
            settings.clear();
        }
        let mut entries = self.reconcile_deny(old, deny);
        entries.extend(self.reconcile_codex(old, settings));
        entries
    }

    /// Met `permissions.deny` de Claude Code en accord avec les règles voulues `wanted` :
    /// retire les règles notées qui n'y sont plus, pose celles qui manquent en une seule
    /// écriture, adopte celles qui y sont déjà. Rend les entrées à noter.
    fn reconcile_deny(&mut self, old: &[Entry], wanted: Vec<String>) -> Vec<Entry> {
        let noted: Vec<&Entry> = old
            .iter()
            .filter(|entry| matches!(entry, Entry::DenyRule { .. }))
            .collect();
        let path = claude_settings(self.paths);
        let mut kept = Vec::new();
        for entry in &noted {
            let still_wanted = matches!(entry, Entry::DenyRule { path: noted_path, value, .. }
                if *noted_path == path && wanted.contains(value));
            if still_wanted || !self.remove_deny(entry) {
                kept.push((*entry).clone());
            }
        }
        if wanted.is_empty() {
            return kept;
        }
        let found = match enforced::read_settings(&path) {
            Ok(found) => found,
            Err(e) => {
                self.fail(e);
                return kept;
            }
        };
        let present = found
            .as_ref()
            .map(|(_, rules)| rules.clone())
            .unwrap_or_default();
        let missing: Vec<String> = wanted
            .iter()
            .filter(|rule| !present.contains(rule))
            .cloned()
            .collect();
        let previous = |rule: &String| {
            kept.iter().find_map(|entry| match entry {
                Entry::DenyRule {
                    path: noted_path,
                    value,
                    adopted,
                    ..
                } if *noted_path == path && value == rule => Some(*adopted),
                _ => None,
            })
        };
        let mut created = kept
            .iter()
            .filter_map(|entry| match entry {
                Entry::DenyRule {
                    path: noted_path,
                    created,
                    ..
                } if *noted_path == path => Some(*created),
                _ => None,
            })
            .max()
            .unwrap_or_default();
        let posed = if missing.is_empty() {
            Vec::new()
        } else {
            match self.add_deny(
                &path,
                found.as_ref().map(|(text, _)| text.as_str()),
                &missing,
            ) {
                Some(made) => {
                    created = created.max(made);
                    missing
                }
                None => Vec::new(),
            }
        };
        let mut entries: Vec<Entry> = kept
            .iter()
            .filter(|entry| {
                !matches!(entry, Entry::DenyRule { path: noted_path, value, .. }
                    if *noted_path == path && wanted.contains(value))
            })
            .cloned()
            .collect();
        for rule in &wanted {
            let adopted = if posed.contains(rule) {
                false
            } else {
                match (previous(rule), present.contains(rule)) {
                    // Déjà notée : elle garde son origine, même si la pose vient d'échouer.
                    (Some(adopted), _) => adopted,
                    // Dans le fichier sans que McpHub l'y ait mise : écrite à la main, adoptée.
                    (None, true) => true,
                    (None, false) => continue,
                }
            };
            entries.push(Entry::DenyRule {
                tool: "claude".into(),
                path: path.clone(),
                value: rule.clone(),
                adopted,
                created,
            });
        }
        entries
    }

    /// Écrit `updated` dans le fichier de Codex `path`, dont `found` est le texte lu, après
    /// la copie gardée avant la première modification. False quand rien n'a pu être écrit.
    fn write_codex(&mut self, path: &Path, found: &str, updated: &str) -> bool {
        let real = match enforced::real_path(path) {
            Ok(real) => real,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        if !self.backup_settings(path, &real, enforced::CODEX_BACKUP) {
            return false;
        }
        match enforced::write_settings(&real, Some(found), updated) {
            Ok(()) => true,
            Err(e) => {
                self.fail(e);
                false
            }
        }
    }

    /// Défait dans le fichier de Codex un réglage noté : ce qu'il y avait à sa place y
    /// revient. Un réglage adopté y était avant McpHub : il reste. False quand le fichier n'a
    /// pas pu être modifié : l'entrée doit rester notée.
    fn remove_codex(&mut self, entry: &Entry) -> bool {
        let Entry::CodexSetting {
            path,
            setting,
            adopted,
            before,
            ..
        } = entry
        else {
            return true;
        };
        let shown = display(self.paths, path);
        let found = match codex::read_config(path) {
            Ok(Some(text)) => text,
            Ok(None) => return true,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        let refused = |e: String| format!("{}: {} {}", setting.label(), shown, e);
        if *adopted {
            return match codex::find(&found, setting) {
                Ok(codex::Found::On) => {
                    self.skip(format!(
                        "{}: {} was disabled there before McpHub, left as it is",
                        shown,
                        setting.label()
                    ));
                    true
                }
                Ok(_) => true,
                Err(e) => {
                    self.fail(refused(e));
                    false
                }
            };
        }
        let updated = match codex::restore(&found, setting, *before) {
            Ok(Some(updated)) => updated,
            Ok(None) => return true,
            Err(e) => {
                self.fail(refused(e));
                return false;
            }
        };
        if !self.dry_run && !self.write_codex(path, &found, &updated) {
            return false;
        }
        self.did(format!("stop disabling {} in {}", setting.label(), shown));
        true
    }

    /// Met le fichier de Codex en accord avec les réglages voulus `wanted` : défait les
    /// réglages notés qui ne le sont plus, pose ceux qui manquent en une seule écriture,
    /// adopte ceux qui y sont déjà. Un serveur ou un plugin que le fichier ne décrit pas
    /// n'y est pas créé. Rend les entrées à noter.
    fn reconcile_codex(&mut self, old: &[Entry], wanted: Vec<codex::Setting>) -> Vec<Entry> {
        let path = codex_config(self.paths);
        let still_wanted = |entry: &Entry| {
            matches!(entry, Entry::CodexSetting { path: noted_path, setting, .. }
                if *noted_path == path && wanted.contains(setting))
        };
        let mut kept = Vec::new();
        for entry in old {
            if !matches!(entry, Entry::CodexSetting { .. }) {
                continue;
            }
            if still_wanted(entry) || !self.remove_codex(entry) {
                kept.push(entry.clone());
            }
        }
        if wanted.is_empty() {
            return kept;
        }
        let (mut entries, noted): (Vec<Entry>, Vec<Entry>) =
            kept.into_iter().partition(|entry| !still_wanted(entry));
        let text = match codex::read_config(&path) {
            Ok(Some(text)) => text,
            // Sans fichier, Codex n'a ni serveur ni plugin à couper, et plus rien de McpHub.
            Ok(None) => return entries,
            Err(e) => {
                self.fail(e);
                entries.extend(noted);
                return entries;
            }
        };
        let shown = display(self.paths, &path);
        let previous = |wanted: &codex::Setting| {
            noted
                .iter()
                .find(|entry| matches!(entry, Entry::CodexSetting { setting, .. } if setting == wanted))
                .cloned()
        };
        let entry_for =
            |setting: &codex::Setting, adopted: bool, before: codex::Before| Entry::CodexSetting {
                tool: "codex".into(),
                path: path.clone(),
                setting: setting.clone(),
                adopted,
                before,
            };
        // Ce que devient chaque réglage voulu, dans l'ordre : son entrée, ou la pose à écrire.
        let mut working = text.clone();
        let mut outcomes: Vec<(&codex::Setting, Result<Entry, codex::Before>)> = Vec::new();
        for setting in &wanted {
            let refused = |e: String| format!("{}: {} {}", setting.label(), shown, e);
            let step = match codex::find(&working, setting) {
                // Rien à couper dans le fichier : rien de McpHub n'y reste non plus.
                Ok(codex::Found::NoTarget) => continue,
                Ok(codex::Found::On) => Ok(None),
                Ok(codex::Found::Off) => codex::apply(&working, setting).map(Some),
                Err(e) => Err(e),
            };
            match step {
                Ok(Some((updated, before))) => {
                    working = updated;
                    outcomes.push((setting, Err(before)));
                }
                // Déjà coupé : noté, il garde son origine ; sinon il a été écrit à la main.
                Ok(None) => outcomes.push((
                    setting,
                    Ok(previous(setting)
                        .unwrap_or_else(|| entry_for(setting, true, codex::Before::Unset))),
                )),
                Err(e) => {
                    self.fail(refused(e));
                    if let Some(entry) = previous(setting) {
                        outcomes.push((setting, Ok(entry)));
                    }
                }
            }
        }
        let written = working == text || self.dry_run || self.write_codex(&path, &text, &working);
        let mut settled = Vec::new();
        for (setting, outcome) in outcomes {
            match outcome {
                Ok(entry) => settled.push(entry),
                Err(before) if written => {
                    self.did(format!("disable {} in {}", setting.label(), shown));
                    settled.push(entry_for(setting, false, before));
                }
                Err(_) => settled.extend(previous(setting)),
            }
        }
        // Les outils d'un serveur partagent sa liste : créée par McpHub, elle part avec le
        // dernier d'entre eux, quel que soit celui dont la pose l'a créée.
        let created: Vec<String> = settled
            .iter()
            .filter_map(|entry| match entry {
                Entry::CodexSetting {
                    setting: codex::Setting::Tool { server, .. },
                    adopted: false,
                    before: codex::Before::NoList,
                    ..
                } => Some(server.clone()),
                _ => None,
            })
            .collect();
        for entry in &mut settled {
            if let Entry::CodexSetting {
                setting: codex::Setting::Tool { server, .. },
                adopted: false,
                before,
                ..
            } = entry
            {
                if created.contains(server) {
                    *before = codex::Before::NoList;
                }
            }
        }
        entries.extend(settled);
        entries
    }

    /// Quand plus aucun plugin n'est installé par elle, retire la place de marché locale
    /// de Claude Code et son fichier généré.
    fn drop_marketplace_if_unused(&mut self, entries: &[Entry]) {
        if entries
            .iter()
            .any(|e| matches!(e, Entry::ClaudePlugin { .. }))
        {
            return;
        }
        let marketplace = plugins::marketplace_id(&self.paths.plugins());
        if plugins::marketplace_known(&self.paths.claude, marketplace) {
            if !self.dry_run {
                if let Err(e) = plugins::claude_cli(
                    &self.paths.home,
                    &["plugin", "marketplace", "remove", marketplace],
                ) {
                    self.fail(e);
                    return;
                }
            }
            self.did(format!(
                "remove marketplace {} from Claude Code",
                marketplace
            ));
        }
        let market = plugins::marketplace_path(&self.paths.plugins());
        if market.is_file() {
            self.remove_file(&market, format!("remove {}", display(self.paths, &market)));
        }
    }

    fn drop_or_write(&mut self, path: &Path, updated: &str, created_file: bool, what: String) {
        if created_file && updated.trim().is_empty() {
            self.remove_file(path, what);
        } else {
            self.write(path, updated, what);
        }
    }

    /// Liens de `~/.cursor/skills` qui pointent dans le dossier des agents : le branchement
    /// fait à la main avant MemoryPilot. Cursor reçoit les mêmes skills par `~/.agents/skills`,
    /// ils feraient donc apparaître chaque skill deux fois.
    ///
    /// Un lien n'est retiré que si sa propriété est établie : sa cible écrite désigne un skill
    /// personnel du dossier des agents lui-même. Un lien vers un autre dossier reste, même
    /// quand ce dossier est aussi celui où mène un skill des agents (un skill lié depuis un
    /// dépôt de l'utilisateur, par exemple) : rien ne dit qu'il est du branchement. Un lien
    /// noté au manifeste est, lui, retiré par `reconcile` dès qu'il n'est plus voulu.
    fn remove_legacy_cursor_links(&mut self) {
        let Some(dir) = cursor_skills_dir(self.paths) else {
            return;
        };
        let relinked: Vec<PathBuf> = list_skills(self.paths)
            .into_iter()
            .filter(|(_, skill)| skill.starts_with(self.paths.skills()))
            .filter_map(|(_, skill)| skill.canonicalize().ok())
            .collect();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        // Seulement les liens vers un skill relié dans ~/.agents/skills : tout le reste
        // (vendor, plugins, autres dossiers) est laissé à Cursor.
        let mut links: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| link::is_link(p))
            .filter(|p| points_into(p, &self.paths.agents))
            .filter(|p| {
                p.canonicalize()
                    .is_ok_and(|target| relinked.contains(&target))
            })
            .collect();
        links.sort();
        for link in links {
            let shown = display(self.paths, &link);
            self.remove_link(
                &link,
                format!(
                    "remove legacy link {} (Cursor reads ~/.agents/skills)",
                    shown
                ),
            );
        }
    }

    /// Met le branchement en accord avec `tools` : retire les entrées notées qui ne sont plus
    /// voulues, crée ou régénère les voulues. N'écrit que ce qui diffère.
    fn reconcile(&mut self, old: &[Entry], tools: &[String]) -> Vec<Entry> {
        if tools.iter().any(|t| t == "cursor") {
            self.remove_legacy_cursor_links();
        }
        // The shared marketplace and adapters also exist on machines without Claude.
        let standalone = !tools.is_empty() && !tools.iter().any(|t| t == "claude");
        let root = self.paths.plugins();
        if standalone
            && !self.dry_run
            && plugin_servers::delivery_hub(&self.paths.hub_config).is_some()
        {
            for plugin in plugins::list(&root) {
                if !self.hand_servers_to_hub(&root, &plugin.dir, &plugin.name) {
                    return old.to_vec();
                }
            }
        }
        let wanted = desired(self.paths, tools);
        let mut kept = Vec::new();
        for entry in old {
            if matches!(entry, Entry::DenyRule { .. } | Entry::CodexSetting { .. }) {
                continue;
            }
            if wanted
                .iter()
                .any(|w| same_slot(w, entry) && w.tool() == entry.tool())
            {
                continue;
            }
            // The standalone marketplace still references the shared adapter.
            if let Entry::ClaudePlugin { name, path, .. } = entry {
                if standalone && path.is_dir() {
                    if !self.uninstall_claude_plugin(name) {
                        kept.push(entry.clone());
                    }
                    continue;
                }
            }
            if !self.remove(entry) {
                kept.push(entry.clone());
            }
        }
        for want in wanted {
            let previous = old.iter().find(|e| same_slot(e, &want));
            let before = self.report.skipped.len();
            let owner = want.tool().to_owned();
            if let Some(entry) = self.ensure(want, previous) {
                kept.push(entry);
            }
            for index in before..self.report.skipped.len() {
                self.report.skipped_owners.insert(index, owner.clone());
            }
        }
        if old.iter().any(|e| matches!(e, Entry::ClaudePlugin { .. })) {
            self.drop_marketplace_if_unused(&kept);
        }
        if standalone && !self.dry_run && !plugins::list(&root).is_empty() {
            let hub = plugin_servers::delivery_hub(&self.paths.hub_config);
            if hub.is_some() {
                self.write(
                    &plugins::marketplace_path(&root),
                    &plugins::render_marketplace(&root, hub.as_ref()),
                    "refresh shared plugin marketplace".into(),
                );
            }
        }
        kept.extend(self.reconcile_enforced(old, tools));
        kept
    }
}

/// Fin (exclue) de la chaîne JSON qui commence à `start` (un `"`).
pub(super) fn json_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Fin (exclue) de la valeur JSON qui commence à `start`.
pub(super) fn json_value_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i = json_string_end(bytes, i)?;
                if depth == 0 {
                    return Some(i);
                }
                continue;
            }
            b'[' | b'{' => depth += 1,
            b']' | b'}' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            b',' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    Some(i)
}

pub(super) fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Plages des membres de l'objet ou du tableau qui s'ouvre à `open` : pour un objet
/// `(clé, début_valeur, fin_valeur)`, pour un tableau `("", début, fin)`.
fn json_members(text: &str, open: usize) -> Option<Vec<(String, usize, usize)>> {
    let bytes = text.as_bytes();
    let is_object = bytes.get(open) == Some(&b'{');
    let mut out = Vec::new();
    let mut i = skip_ws(bytes, open + 1);
    loop {
        match bytes.get(i)? {
            b']' | b'}' => return Some(out),
            b',' => i = skip_ws(bytes, i + 1),
            _ => {
                let mut name = String::new();
                if is_object {
                    let end = json_string_end(bytes, i)?;
                    name = serde_json::from_str(&text[i..end]).ok()?;
                    i = skip_ws(bytes, end);
                    if bytes.get(i) != Some(&b':') {
                        return None;
                    }
                    i = skip_ws(bytes, i + 1);
                }
                let end = json_value_end(bytes, i)?;
                out.push((name, i, end));
                i = skip_ws(bytes, end);
            }
        }
    }
}

/// Ajoute la chaîne `value` au tableau de premier niveau `key`, en modifiant le texte sur
/// place pour garder le reste du fichier (ordre, mise en page). Le résultat est comparé à
/// la même modification faite sur le JSON analysé.
fn json_array_add(text: &str, key: &str, value: &str) -> Option<String> {
    let mut expected: Value = serde_json::from_str(text).ok()?;
    let list = expected
        .as_object_mut()?
        .entry(key.to_string())
        .or_insert_with(|| json!([]));
    list.as_array_mut()?.push(json!(value));
    let item = serde_json::to_string(value).ok()?;
    let bytes = text.as_bytes();
    let root = skip_ws(bytes, 0);
    let members = json_members(text, root)?;
    let updated = match members.iter().find(|(name, _, _)| name == key) {
        Some((_, start, end)) => {
            let items = json_members(text, *start)?;
            match items.last() {
                Some((_, _, last_end)) => {
                    format!("{}, {}{}", &text[..*last_end], item, &text[*last_end..])
                }
                None => format!("{}[{}]{}", &text[..*start], item, &text[*end..]),
            }
        }
        None if members.is_empty() => {
            let close = text[root..].find('}')? + root;
            format!(
                "{}{{\n  {}: [{}]\n{}",
                &text[..root],
                serde_json::to_string(key).ok()?,
                item,
                &text[close..]
            )
        }
        None => format!(
            "{}\n  {}: [{}],{}",
            &text[..root + 1],
            serde_json::to_string(key).ok()?,
            item,
            &text[root + 1..]
        ),
    };
    let updated = if updated.ends_with('\n') {
        updated
    } else {
        updated + "\n"
    };
    (serde_json::from_str::<Value>(&updated).ok()? == expected).then_some(updated)
}

/// Retire la chaîne `value` du tableau de premier niveau `key`, sur place.
fn json_array_remove(text: &str, key: &str, value: &str) -> Option<String> {
    let mut expected: Value = serde_json::from_str(text).ok()?;
    let list = expected.get_mut(key)?.as_array_mut()?;
    let before = list.len();
    list.retain(|v| v.as_str() != Some(value));
    if list.len() == before {
        return None;
    }
    let bytes = text.as_bytes();
    let root = skip_ws(bytes, 0);
    let (_, open, _) = json_members(text, root)?
        .into_iter()
        .find(|(name, _, _)| name == key)?;
    let items = json_members(text, open)?;
    let matches: Vec<usize> = (0..items.len())
        .filter(|&i| {
            serde_json::from_str::<Value>(&text[items[i].1..items[i].2])
                .ok()
                .and_then(|v| v.as_str().map(|s| s == value))
                == Some(true)
        })
        .collect();
    let [index] = matches[..] else { return None };
    let (cut_start, cut_end) = if index > 0 {
        (items[index - 1].2, items[index].2)
    } else if let Some(next) = items.get(1) {
        (items[0].1, next.1)
    } else {
        (items[0].1, items[0].2)
    };
    let mut updated = text.to_string();
    updated.replace_range(cut_start..cut_end, "");
    (serde_json::from_str::<Value>(&updated).ok()? == expected).then_some(updated)
}

fn parse_tools(args: &[String]) -> Result<Option<Vec<String>>, String> {
    let value = args
        .iter()
        .position(|a| a == "--tools")
        .map(|pos| args.get(pos + 1).cloned().unwrap_or_default())
        .or_else(|| {
            args.iter()
                .find_map(|a| a.strip_prefix("--tools=").map(String::from))
        });
    let Some(value) = value else { return Ok(None) };
    let mut tools = Vec::new();
    for id in value
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "none")
    {
        if !TOOLS.iter().any(|(t, _)| *t == id) {
            return Err(format!(
                "unknown tool '{}' (known: {})",
                id,
                TOOLS.iter().map(|(t, _)| *t).collect::<Vec<_>>().join(", ")
            ));
        }
        tools.push(id);
    }
    Ok(Some(tools))
}

fn ordered(tools: impl IntoIterator<Item = String>) -> Vec<String> {
    let set: Vec<String> = tools.into_iter().collect();
    TOOLS
        .iter()
        .map(|(t, _)| t.to_string())
        .filter(|t| set.contains(t))
        .collect()
}

/// Crée `agents/` avec un AGENTS.md d'exemple seulement. Ne touche jamais à un dossier existant.
fn create_agents_dir(paths: &Paths, dry_run: bool) -> Result<bool, String> {
    if paths.agents.exists() || link::is_link(&paths.agents) {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }
    let io = |e: std::io::Error| format!("{}: {}", paths.agents.display(), e);
    std::fs::create_dir_all(paths.agents.join("rules")).map_err(io)?;
    std::fs::create_dir_all(paths.skills()).map_err(io)?;
    std::fs::create_dir_all(paths.agents.join("vendor")).map_err(io)?;
    std::fs::write(paths.rules(), RULES_TEMPLATE).map_err(io)?;
    Ok(true)
}

/// Point d'entrée de `agents list-tools` : les outils détectés sur cette machine.
pub fn list_tools() -> i32 {
    let Some(paths) = Paths::from_env() else {
        eprintln!("Cannot find home directory");
        return 1;
    };
    let manifest = load_manifest(&paths).ok().flatten();
    let enforced = manifest.as_ref().and_then(|_| enforced_state().ok());
    let wanted = manifest
        .as_ref()
        .map(|manifest| desired(&paths, &manifest.tools))
        .unwrap_or_default();
    let mut caveats = Vec::new();
    for (id, name) in TOOLS {
        if !detected(&paths, id) {
            continue;
        }
        println!("{}\t{}", id, name);
        match &manifest {
            Some(manifest) if manifest.tools.iter().any(|tool| tool == id) => {
                caveats.extend(caveat_lines(
                    id,
                    &tool_contents(&paths, manifest, &wanted, enforced.as_ref(), id),
                ))
            }
            // Pas encore branché : la réserve connue d'avance, celle des règles.
            _ => {
                let reading = coverage::rules(id, false);
                if reading.state.needs_attention() {
                    caveats.extend(caveat_lines(
                        id,
                        &[Content {
                            kind: "rules",
                            state: reading.state,
                            location: None,
                            detail: reading.detail,
                            action: reading.action.map(String::from),
                            source: None,
                        }],
                    ));
                }
            }
        }
    }
    // Les réserves après la liste, en lignes de commentaire : la liste reste lisible par un script.
    for line in caveats {
        println!("# {}", line);
    }
    0
}

/// Ce qu'un branchement (`setup`) ou un débranchement (`uninstall`) a fait, pour `--json`.
#[derive(Debug, Default, PartialEq)]
pub struct WiringOutcome {
    pub dry_run: bool,
    /// Le dossier des agents vient d'être créé (`setup` seulement).
    pub created: bool,
    /// Les outils retirés (`uninstall` seulement).
    pub removed: Vec<String>,
    /// Les outils branchés une fois la commande passée.
    pub tools: Vec<String>,
    pub done: Vec<String>,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
}

/// Un refus de `setup` ou d'`uninstall` avant toute écriture : le code de sortie de la ligne
/// de commande et le message.
pub struct WiringRefusal {
    pub exit: i32,
    pub message: String,
}

fn refusal(exit: i32, message: String) -> WiringRefusal {
    WiringRefusal { exit, message }
}

/// `identifiant` est-il celui d'un outil que `setup --tools` accepte ?
pub fn known_tool(id: &str) -> bool {
    TOOLS.iter().any(|(tool, _)| *tool == id)
}

/// Le branchement de `agents setup` : crée le dossier s'il manque, puis branche les outils
/// demandés (ceux détectés sans `--tools`) en plus de ceux qui le sont déjà.
fn setup_run(paths: &Paths, args: &[String]) -> Result<(Manifest, Report, bool), WiringRefusal> {
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let chosen = parse_tools(args).map_err(|e| refusal(2, e))?;
    let created = create_agents_dir(paths, dry_run).map_err(|e| {
        refusal(
            1,
            format!("Cannot create {}: {}", paths.agents.display(), e),
        )
    })?;
    let manifest = load_manifest(paths)
        .map_err(|e| {
            refusal(
                1,
                format!("Unreadable manifest, not modifying anything: {}", e),
            )
        })?
        .unwrap_or_default();
    let picked = chosen.unwrap_or_else(|| {
        TOOLS
            .iter()
            .map(|(t, _)| t.to_string())
            .filter(|t| detected(paths, t))
            .collect()
    });
    let tools = ordered(manifest.tools.iter().cloned().chain(picked));
    let mut ctx = Ctx {
        paths,
        dry_run,
        report: Report::default(),
    };
    let entries = ctx.reconcile(&manifest.entries, &tools);
    // Comme dans `sync_now` : après une erreur, une empreinte vide fait réessayer la
    // synchronisation suivante (l'installation d'un plugin qui a échoué, par exemple).
    let inputs = if ctx.report.errors.is_empty() {
        inputs_fingerprint(paths, &tools)
    } else {
        String::new()
    };
    let new_manifest = Manifest {
        version: MANIFEST_VERSION,
        agents_dir: paths.agents.clone(),
        inputs,
        tools: tools.clone(),
        entries,
    };
    if !dry_run {
        if let Err(e) = save_manifest(paths, &new_manifest) {
            ctx.fail(e);
        }
        if let Err(e) = write_catalog(paths, &tools) {
            ctx.fail(e);
        }
    }
    Ok((new_manifest, ctx.report, created))
}

/// Point d'entrée de `agents setup [--tools a,b] [--dry-run]`.
pub fn setup_agents(args: &[String]) -> i32 {
    let Some(paths) = Paths::from_env() else {
        eprintln!("Cannot find home directory");
        return 1;
    };
    match setup_run(&paths, args) {
        Ok((manifest, report, created)) => {
            let dry_run = args.iter().any(|a| a == "--dry-run");
            print_summary(&paths, &manifest, &report, created, dry_run);
            0
        }
        Err(refused) => {
            eprintln!("{}", refused.message);
            refused.exit
        }
    }
}

/// `agents setup`, avec ce qu'il a fait : mêmes écritures que `setup_agents`.
pub fn setup_now(args: &[String]) -> Result<WiringOutcome, WiringRefusal> {
    let paths =
        Paths::from_env().ok_or_else(|| refusal(1, "Cannot find home directory".to_string()))?;
    let (manifest, report, created) = setup_run(&paths, args)?;
    Ok(WiringOutcome {
        dry_run: args.iter().any(|a| a == "--dry-run"),
        created,
        removed: Vec::new(),
        tools: manifest.tools,
        done: report.done,
        skipped: report.skipped,
        errors: report.errors,
    })
}

fn print_summary(
    paths: &Paths,
    manifest: &Manifest,
    report: &Report,
    created: bool,
    dry_run: bool,
) {
    let agents = display(paths, &paths.agents);
    if dry_run {
        println!("Dry run: nothing written.");
        if created {
            println!(
                "would create {}/ (rules/AGENTS.md, skills/, vendor/)",
                agents
            );
        }
    } else if created {
        println!("Created {}/ for your own rules and skills.", agents);
    } else {
        println!("Rules and skills folder: {}/ (left as is)", agents);
    }
    if created {
        println!();
        println!("  Rules:  {}/rules/AGENTS.md", agents);
        println!(
            "  Skills: {}/skills/<name>/SKILL.md (Agent Skills format)",
            agents
        );
        println!();
        println!("  They are yours: McpHub ships none and never overwrites them.");
        println!("  They are wired into your tools automatically. New skills and rule changes");
        println!("  are picked up by McpHub agents sync, which the daemon runs every two minutes");
        println!("  on the agents folder of the McpHub folder.");
        println!("  Claude Desktop (chat) cannot be wired: its rules and skills live in your claude.ai account.");
    }
    println!();
    for line in &report.done {
        println!("  ✓ {}", line);
    }
    let wired: Vec<&str> = manifest.tools.iter().map(|t| tool_name(t)).collect();
    println!(
        "  Wired: {}",
        if wired.is_empty() {
            "none".to_string()
        } else {
            wired.join(", ")
        }
    );
    let not_wired: Vec<&str> = TOOLS
        .iter()
        .filter(|(t, _)| !manifest.tools.iter().any(|m| m == t) && detected(paths, t))
        .map(|(_, n)| *n)
        .collect();
    if !not_wired.is_empty() {
        println!(
            "  Detected, not wired: {} (McpHub agents setup --tools ...)",
            not_wired.join(", ")
        );
    }
    for line in &report.skipped {
        println!("  - skipped: {}", line);
    }
    for line in &report.errors {
        println!("  ✗ {}", line);
    }
    // McpHub sait ce qu'il a écrit, pas ce que l'outil charge : une ligne par réserve.
    let enforced = (!dry_run).then(|| enforced_state().ok()).flatten();
    let wanted = desired(paths, &manifest.tools);
    for tool in &manifest.tools {
        for line in caveat_lines(
            tool,
            &tool_contents(paths, manifest, &wanted, enforced.as_ref(), tool),
        ) {
            println!("  ! {}", line);
        }
    }
    if !manifest.tools.is_empty() {
        println!("  {}", coverage::SESSION_NOTE);
    }
    if created {
        println!();
        println!("  Undo: McpHub agents uninstall [--tools ...] (your files stay).");
    }
}

/// Une ligne dans `logs/agents-sync.log`. À l'ancien emplacement c'est le journal que
/// MemoryPilot tient aussi (même fichier, mêmes lignes), et sa racine n'est jamais créée ici.
fn sync_log(message: &str) {
    use std::io::Write;
    let places = layout::Places::from_env();
    let in_hub = places.location() == layout::Location::Hub;
    let Some(root) = places.root().filter(|r| in_hub || r.is_dir()) else {
        return;
    };
    let path = layout::path_in(&root, layout::Area::Logs, SYNC_LOG);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{} {}", super::log_stamp(), message);
    }
}

/// Ce qu'une synchronisation a fait.
#[derive(Debug, Default, PartialEq)]
pub struct SyncOutcome {
    /// Faux tant que `agents setup` n'a branché aucun outil (pas de manifeste) : rien n'est fait.
    pub set_up: bool,
    /// `catalog.json` a été réécrit.
    pub catalog_updated: bool,
    pub done: Vec<String>,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
}

/// Point d'entrée de `agents sync`, appelable tel quel par le démon. N'échoue jamais ;
/// n'écrit rien quand les entrées correspondent au manifeste.
pub fn sync_agents() {
    sync_now();
}

/// La synchronisation de `sync_agents`, avec ce qu'elle a fait : mêmes écritures, mêmes
/// lignes au journal.
fn health_path() -> Option<PathBuf> {
    layout::path(layout::Area::State, "agent-health.json")
}

pub fn sync_health() -> Value {
    let Some(path) = health_path() else {
        return Value::Null;
    };
    match std::fs::read(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"unavailable":true})),
        Err(_) => json!({"unavailable":true}),
    }
}

// Report only what the synchronizer can prove. Never persist process output,
// credentials or paths from another agent's untrusted error messages.
fn next_health(
    previous: &Value,
    report: &SyncOutcome,
    now: u64,
    changed: bool,
    connected: &[String],
    owners: &std::collections::BTreeMap<usize, String>,
) -> Value {
    let mut conflicts = report
        .skipped
        .iter()
        .filter_map(|line| line.strip_suffix(" (name already taken)"))
        .filter_map(|path| Path::new(path).file_name()?.to_str().map(str::to_owned))
        .collect::<Vec<_>>();
    conflicts.sort();
    conflicts.dedup();
    let mut blocked = report.skipped.len();
    if !changed {
        if let Some(paths) = previous["conflicts"].as_array() {
            conflicts = paths
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        blocked = previous["skipped"].as_u64().unwrap_or_default() as usize;
    }
    let errors = report
        .errors
        .iter()
        .map(|message| {
            if message.contains("claude command not found") {
                "Claude Code executable not found"
            } else if message.starts_with("claude ") {
                "Claude Code plugin synchronization failed"
            } else if message.starts_with("catalog:") {
                "Agent catalog update failed"
            } else {
                "Synchronization failed"
            }
        })
        .collect::<Vec<_>>();
    let mut state = json!({"last_attempt":now,"last_success":previous["last_success"],"conflicts":conflicts,
        "errors":errors,"skipped":blocked,"agents":{}});
    if report.errors.is_empty() && blocked == 0 {
        state["last_success"] = json!(now);
    }
    for id in connected {
        // Use the writer's logical owner even with a custom agent directory.
        let reads_claude = id == "claude" || (id == "cursor" && !shared_skills_needed(connected));
        let local = report
            .skipped
            .iter()
            .enumerate()
            .filter(
                |(index, line)| match owners.get(index).map(String::as_str) {
                    Some(SHARED_SKILLS) => !reads_claude,
                    Some("claude") if line.contains("/skills/") => reads_claude,
                    Some(owner) => owner == id,
                    None => line.contains(&format!(".{id}/")),
                },
            )
            .map(|(_, line)| line)
            .collect::<Vec<_>>();
        let mut names = local
            .iter()
            .filter_map(|line| line.strip_suffix(" (name already taken)"))
            .filter_map(|path| Path::new(path).file_name()?.to_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        let names = if changed {
            json!(names)
        } else {
            previous["agents"][id]["conflicts"].clone()
        };
        let specific = report.errors.iter().all(|line| line.starts_with("claude "));
        let failed = !report.errors.is_empty() && (id == "claude" || !specific);
        let mut skipped = local.len();
        if !changed && blocked > 0 {
            skipped = previous["agents"][id]["skipped"]
                .as_u64()
                .unwrap_or_default() as usize;
        }
        let success = !failed && skipped == 0;
        state["agents"][id] = json!({
            "last_success":if success{json!(now)}else{previous["agents"][id]["last_success"].clone()},
            "conflicts":names, "skipped":skipped, "state":if failed{"error"}else if skipped>0{"conflict"}else{"synced"}
        });
    }
    state
}

#[derive(Default)]
struct DeliveryCheck {
    changed: bool,
    connected: Vec<String>,
    owners: std::collections::BTreeMap<usize, String>,
}

pub fn sync_now() -> SyncOutcome {
    let mut checked = DeliveryCheck::default();
    let mut outcome = sync_pass(&mut checked);
    if outcome.set_up {
        let DeliveryCheck {
            changed,
            connected,
            owners,
        } = checked;
        // A no-op is not a new successful delivery. Preserve the previous
        // timestamp and the zero-write contract, including after a move.
        let previous = sync_health();
        let recovered = previous["errors"].as_array().is_some_and(|errors| {
            !errors.is_empty()
                && errors
                    .iter()
                    .all(|message| message == "Agent catalog update failed")
        });
        if !changed && !outcome.catalog_updated && outcome.errors.is_empty() && !recovered {
            return outcome;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let state = next_health(&previous, &outcome, now, changed, &connected, &owners);
        let Some(path) = health_path() else {
            outcome
                .errors
                .push("Missing synchronization state directory".into());
            return outcome;
        };
        if let Err(error) = write_if_changed(&path, &state.to_string()) {
            sync_log("sync error: could not record synchronization state");
            outcome
                .errors
                .push(format!("Cannot record synchronization state: {error}"));
        }
    }
    outcome
}

#[cfg(test)]
mod health_tests {
    use super::*;
    #[test]
    fn shared_names_are_only_reported_to_agents_that_read_the_shared_folder() {
        let connected = vec!["claude".into(), "codex".into()];
        let report = SyncOutcome {
            skipped: vec![
                "~/.agents/skills/a (name already taken)".into(),
                "~/custom/skills/b (name already taken)".into(),
            ],
            ..Default::default()
        };
        let owners =
            std::collections::BTreeMap::from([(0, SHARED_SKILLS.into()), (1, "claude".into())]);
        let health = next_health(&Value::Null, &report, 12, true, &connected, &owners);
        assert_eq!(health["agents"]["claude"]["conflicts"], json!(["b"]));
        assert_eq!(health["agents"]["codex"]["conflicts"], json!(["a"]));
        assert_eq!(health["agents"]["claude"]["skipped"], 1);
    }

    #[test]
    fn failed_and_skipped_work_is_not_reported_as_success() {
        let connected = vec!["claude".to_owned(), "codex".to_owned()];
        let mut report = SyncOutcome::default();
        let ok = next_health(
            &Value::Null,
            &report,
            10,
            true,
            &connected,
            &Default::default(),
        );
        report
            .errors
            .push("claude command not found (sample)".into());
        report
            .skipped
            .push("~/.claude/skills/personal (name already taken)".into());
        let failed = next_health(&ok, &report, 15, true, &connected, &Default::default());
        assert_eq!(failed["last_success"], 10);
        assert_eq!(failed["agents"]["claude"]["state"], "error");
        assert_eq!(failed["agents"]["codex"]["last_success"], 15);
        assert!(!failed.to_string().contains("sample"));
        report.errors.clear();
        let conflict = next_health(&failed, &report, 20, true, &connected, &Default::default());
        assert_eq!(conflict["conflicts"], json!(["personal"]));
        report.skipped.clear();
        let unchanged = next_health(
            &conflict,
            &report,
            25,
            false,
            &connected,
            &Default::default(),
        );
        assert_eq!(unchanged["agents"]["claude"]["state"], "conflict");
        assert_eq!(unchanged["last_success"], 10);
        let repaired = next_health(
            &unchanged,
            &report,
            30,
            true,
            &connected,
            &Default::default(),
        );
        assert_eq!(repaired["last_success"], 30);
        assert_eq!(repaired["agents"]["claude"]["state"], "synced");
    }
}

fn sync_pass(checked: &mut DeliveryCheck) -> SyncOutcome {
    let mut outcome = SyncOutcome::default();
    let Some(paths) = Paths::from_env() else {
        outcome.errors.push("Cannot find home directory".into());
        return outcome;
    };
    let manifest = match load_manifest(&paths) {
        Ok(Some(m)) => m,
        Ok(None) => return outcome,
        Err(e) => {
            sync_log(&format!("sync: {}", e));
            outcome.set_up = true;
            outcome.errors.push(e);
            return outcome;
        }
    };
    outcome.set_up = true;
    // Le catalogue suit aussi les modifications de contenu et les déploiements, que
    // l'empreinte ne couvre pas : il est rafraîchi à chaque synchronisation.
    match write_catalog(&paths, &manifest.tools) {
        Ok(written) => outcome.catalog_updated = written,
        Err(e) => {
            sync_log(&format!("sync error: catalog: {}", e));
            outcome.errors.push(format!("catalog: {}", e));
        }
    }
    let inputs = inputs_fingerprint(&paths, &manifest.tools);
    checked.connected = manifest.tools.clone();
    if inputs == manifest.inputs
        && !enforced_drift(&paths, &manifest.tools)
        && !wiring_drift(&manifest.entries)
    {
        return outcome;
    }
    let mut ctx = Ctx {
        paths: &paths,
        dry_run: false,
        report: Report::default(),
    };
    checked.changed = true;
    let entries = ctx.reconcile(&manifest.entries, &manifest.tools);
    // Après une erreur (une commande `claude plugin` en échec, un fichier verrouillé),
    // une empreinte vide fait réessayer la session suivante.
    let inputs = if ctx.report.errors.is_empty() {
        inputs
    } else {
        String::new()
    };
    let tools = manifest.tools.clone();
    let updated = Manifest {
        agents_dir: paths.agents.clone(),
        inputs,
        entries,
        ..manifest
    };
    if let Err(e) = save_manifest(&paths, &updated) {
        ctx.fail(e);
    }
    match write_catalog(&paths, &tools) {
        Ok(written) => outcome.catalog_updated |= written,
        Err(e) => ctx.fail(e),
    }
    for line in &ctx.report.done {
        sync_log(&format!("sync: {}", line));
    }
    for line in &ctx.report.skipped {
        sync_log(&format!("sync: skipped {}", line));
    }
    for line in &ctx.report.errors {
        sync_log(&format!("sync error: {}", line));
    }
    checked.owners = ctx.report.skipped_owners;
    outcome.done = ctx.report.done;
    outcome.skipped = ctx.report.skipped;
    outcome.errors.extend(ctx.report.errors);
    outcome
}

/// Un manifeste existe-t-il : `agents setup` a-t-il branché le dossier ?
pub fn is_set_up() -> bool {
    Paths::from_env().is_some_and(|paths| paths.manifest().is_file())
}

// ─── Dossier déplacé ─────────────────────────────────────────────────────

/// Les formes sous lesquelles l'import des règles de `agents` s'écrit dans un fichier :
/// chemin entier, et `~/...` quand le dossier est sous le dossier personnel.
fn import_lines(paths: &Paths, agents: &Path) -> Vec<String> {
    let rules = agents.join("rules").join("AGENTS.md");
    let mut lines = vec![format!("@{}", rules.display())];
    let shown = display(paths, &rules);
    if shown.starts_with("~/") {
        lines.push(format!("@{}", shown));
    }
    lines
}

impl Ctx<'_> {
    /// Fait pointer le lien `path` vers `target` (voir `link::replace`).
    fn repoint_link(&mut self, path: &Path, target: &Path) {
        let what = format!("repoint link {}", display(self.paths, path));
        if !self.dry_run {
            if let Err(e) = link::replace(target, path, &temp_sibling(path)) {
                self.fail(format!("{}: {}", path.display(), e));
                return;
            }
        }
        self.did(what);
    }

    /// Réécrit les lignes d'import des règles de `old` (notées au manifeste ou écrites à la
    /// main) pour qu'elles lisent celles de `new`. Un fichier lié est modifié là où il est
    /// vraiment : le lien reste.
    fn repoint_import(&mut self, file: &Path, old: &Path, new: &Path) {
        let Ok(real) = file.canonicalize() else {
            return;
        };
        let Ok(content) = std::fs::read_to_string(&real) else {
            return;
        };
        // Un nouveau dossier hors du dossier personnel n'a pas de forme `~/...` : l'ancienne
        // ligne écrite ainsi reçoit alors le chemin entier.
        let after = import_lines(self.paths, new);
        let pairs: Vec<(String, String)> = import_lines(self.paths, old)
            .into_iter()
            .enumerate()
            .map(|(index, before)| (before, after[index.min(after.len() - 1)].clone()))
            .collect();
        let updated: String = content
            .split_inclusive('\n')
            .map(
                |line| match pairs.iter().find(|(before, _)| line.trim() == before) {
                    Some((before, after)) => line.replacen(before.as_str(), after, 1),
                    None => line.to_string(),
                },
            )
            .collect();
        if updated != content {
            let shown = display(self.paths, file);
            self.write(
                &real,
                &updated,
                format!("repoint rules import in {}", shown),
            );
        }
    }
}

/// Le chemin correspondant sous `new`, pour un chemin sous `old` (ou déjà sous `new`).
fn moved_path(path: &Path, old: &Path, new: &Path) -> Option<PathBuf> {
    path.strip_prefix(old)
        .or_else(|_| path.strip_prefix(new))
        .ok()
        .map(|rest| new.join(rest))
}

/// Recâble les outils après le déplacement du dossier de `old` vers `new` : ce que la
/// synchronisation ne répare pas d'elle-même. Elle garde un lien dont la cible a changé (nom
/// pris, ou encore valide à travers la souche laissée à l'ancien chemin), ajouterait un
/// second import à côté de l'ancien, désinstallerait puis réinstallerait chaque plugin de
/// Claude Code, et ne redit jamais à Claude Code où est la place de marché.
///
/// Les liens, la ligne d'import des règles (notée ou écrite à la main), la valeur ajoutée
/// aux fichiers JSON et la place de marché sont donc repris ici, puis une synchronisation
/// régénère les copies de règles. Relançable : ce qui pointe déjà vers `new` est laissé.
/// Avec `dry_run`, le manifeste est lu là où il est et rien n'est écrit.
pub fn retarget(old: &Path, new: &Path, dry_run: bool) -> SyncOutcome {
    let mut outcome = SyncOutcome::default();
    let Some(mut paths) = Paths::from_env() else {
        outcome.errors.push("Cannot find home directory".into());
        return outcome;
    };
    paths.agents = if new.join(MANIFEST_FILE).is_file() {
        new.to_path_buf()
    } else {
        old.to_path_buf()
    };
    let mut manifest = match load_manifest(&paths) {
        Ok(Some(manifest)) => manifest,
        Ok(None) => return outcome,
        Err(e) => {
            outcome.set_up = true;
            outcome.errors.push(e);
            return outcome;
        }
    };
    outcome.set_up = true;
    let marketplace = plugins::marketplace_id(&paths.plugins());
    paths.agents = new.to_path_buf();
    let mut ctx = Ctx {
        paths: &paths,
        dry_run,
        report: Report::default(),
    };
    let old_rules = old.join("rules").join("AGENTS.md");
    let has = |id: &str| manifest.tools.iter().any(|tool| tool == id);
    let mut import_files = Vec::new();
    if has("claude") {
        import_files.push(paths.claude.join("CLAUDE.md"));
    }
    if has("gemini") {
        import_files.push(paths.gemini.join("GEMINI.md"));
    }
    let mut regenerated = Vec::new();
    let mut has_plugins = false;
    for entry in &mut manifest.entries {
        match entry {
            Entry::Link { path, target, .. } => {
                let Some(new_target) = moved_path(target, old, new) else {
                    continue;
                };
                let old_target = new_target
                    .strip_prefix(new)
                    .map(|rest| old.join(rest))
                    .unwrap_or_default();
                if std::fs::read_link(&*path).is_ok_and(|current| current == old_target) {
                    ctx.repoint_link(path, &new_target);
                }
                *target = new_target;
            }
            Entry::Import { path, text, .. } => {
                if *text == import_text(&old_rules) {
                    *text = import_text(&paths.rules());
                }
                if !import_files.contains(path) {
                    import_files.push(path.clone());
                }
            }
            Entry::JsonArray {
                path, key, value, ..
            } => {
                if *value != old_rules.display().to_string() {
                    continue;
                }
                let wanted = paths.rules().display().to_string();
                let updated = std::fs::read_to_string(&*path).ok().and_then(|text| {
                    let without = json_array_remove(&text, key, value)?;
                    json_array_add(&without, key, &wanted)
                });
                if let Some(updated) = updated {
                    let shown = display(&paths, path);
                    ctx.write(path, &updated, format!("repoint rules in {}", shown));
                }
                *value = wanted;
            }
            Entry::ClaudePlugin { path, .. } => {
                has_plugins = true;
                if let Some(new_path) = moved_path(path, old, new) {
                    *path = new_path;
                }
            }
            Entry::Block { path, .. }
            | Entry::File { path, .. }
            | Entry::SubagentFile { path, .. } => regenerated.push(path.clone()),
            Entry::DenyRule { .. } | Entry::CodexSetting { .. } => {}
        }
    }
    for file in &import_files {
        ctx.repoint_import(file, old, new);
    }
    let market_moved = plugins::marketplace_location(&paths.claude, marketplace)
        .is_some_and(|location| location.starts_with(old));
    if has_plugins && market_moved {
        let root = paths.plugins();
        let what = format!(
            "point Claude Code marketplace {} at {}",
            marketplace,
            display(&paths, &root)
        );
        // Ajoutée de nouveau sous le même nom, la place de marché change d'adresse : les
        // plugins installés depuis elle et leur état (activé ou non) restent.
        if dry_run {
            ctx.did(what);
        } else {
            match plugins::claude_cli(
                &paths.home,
                &["plugin", "marketplace", "add", &root.to_string_lossy()],
            ) {
                Ok(()) => ctx.did(what),
                Err(e) => ctx.fail(e),
            }
        }
    }
    if dry_run {
        for path in &regenerated {
            ctx.did(format!("regenerate {}", display(&paths, path)));
        }
        // Le branchement gardé à l'ancien emplacement (`previous_wiring`) laisse la place à
        // celui d'aujourd'hui dès que le dossier est dans celui du hub.
        if previous_wiring() && old_rules.is_file() {
            for (tool, file) in [
                ("gemini", paths.gemini.join("GEMINI.md")),
                ("windsurf", devin_config(&paths).join("AGENTS.md")),
            ] {
                if manifest.tools.iter().any(|wired| wired == tool) {
                    ctx.did(format!("write rules block in {}", display(&paths, &file)));
                }
            }
        }
    } else {
        manifest.agents_dir = new.to_path_buf();
        // Empreinte vide : la synchronisation qui suit refait le branchement en entier.
        manifest.inputs = String::new();
        if let Err(e) = save_manifest(&paths, &manifest) {
            ctx.fail(e);
        }
    }
    outcome.done = ctx.report.done;
    outcome.skipped = ctx.report.skipped;
    outcome.errors = ctx.report.errors;
    if !dry_run {
        for line in &outcome.done {
            sync_log(&format!("move: {}", line));
        }
        for line in &outcome.errors {
            sync_log(&format!("sync error: move: {}", line));
        }
        // Moving an existing installation rewires its files. It is not a
        // new scheduled delivery and must leave the sync timestamps intact.
        let synced = sync_pass(&mut DeliveryCheck::default());
        outcome.catalog_updated = synced.catalog_updated;
        outcome.done.extend(synced.done);
        outcome.skipped.extend(synced.skipped);
        outcome.errors.extend(synced.errors);
    }
    outcome
}

/// Ce qui, dans les outils branchés, désigne encore le dossier `old` : liens, imports,
/// copies de règles générées, place de marché. Vide après un déplacement réussi.
pub fn still_pointing_at(old: &Path) -> Vec<String> {
    let Some(paths) = Paths::from_env() else {
        return Vec::new();
    };
    let home = &paths.home;
    let mut found = Vec::new();
    let link_dirs = [
        paths.claude.join("skills"),
        home.join(".agents/skills"),
        home.join(".cursor/skills"),
        home.join(".cursor/plugins/local"),
        home.join("Documents/Cline/Rules"),
        home.join(".roo/rules"),
    ];
    for dir in link_dirs {
        let mut links: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| std::fs::read_link(path).is_ok_and(|target| target.starts_with(old)))
            .collect();
        links.sort();
        found.extend(
            links
                .iter()
                .map(|link| format!("link {}", display(&paths, link))),
        );
    }
    let old_rules = old.join("rules").join("AGENTS.md");
    let old_shown = display(&paths, &old_rules);
    let imports = import_lines(&paths, old);
    let generated = [
        format!("Generated from {} by MemoryPilot", old_shown),
        format!("Generated from {} by McpHub", old_shown),
        format!("Personal rules from {} (generated", old_shown),
        serde_json::to_string(&old_rules.display().to_string()).unwrap_or_default(),
    ];
    let files = [
        paths.claude.join("CLAUDE.md"),
        paths.gemini.join("GEMINI.md"),
        paths.codex.join("AGENTS.md"),
        home.join(".copilot/copilot-instructions.md"),
        devin_config(&paths).join("AGENTS.md"),
        home.join(".cursor/rules/agents.mdc"),
        paths.opencode.join("opencode.json"),
        home.join("Documents/Cline/Rules").join(LINKED_RULE_NAME),
        home.join(".roo/rules").join(LINKED_RULE_NAME),
    ];
    for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        let imported = content
            .lines()
            .any(|line| imports.iter().any(|import| line.trim() == import));
        if imported || generated.iter().any(|text| content.contains(text.as_str())) {
            found.push(format!("rules in {}", display(&paths, &file)));
        }
    }
    let marketplace = plugins::marketplace_id(&paths.plugins());
    if plugins::marketplace_location(&paths.claude, marketplace).is_some_and(|at| at.starts_with(old)) {
        found.push(format!("Claude Code marketplace {}", marketplace));
    }
    found
}

/// Un outil connu : branché par `agents setup`, détecté sur la machine, ou ni l'un ni l'autre.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolState {
    pub id: &'static str,
    pub name: &'static str,
    pub wired: bool,
    pub detected: bool,
    /// Ce que l'outil branché reçoit, par type de contenu (voir `coverage.rs`). Vide pour un
    /// outil non branché.
    pub contents: Vec<Content>,
}

/// L'entrée du manifeste qui porte les règles de `tool`.
fn rules_entry<'a>(entries: &'a [Entry], tool: &str) -> Option<&'a Entry> {
    entries.iter().find(|entry| {
        entry.tool() == tool
            && match entry {
                Entry::Import { .. }
                | Entry::Block { .. }
                | Entry::File { .. }
                | Entry::JsonArray { .. } => true,
                Entry::Link { path, .. } => path
                    .file_name()
                    .is_some_and(|name| name == LINKED_RULE_NAME),
                Entry::ClaudePlugin { .. }
                | Entry::SubagentFile { .. }
                | Entry::DenyRule { .. }
                | Entry::CodexSetting { .. } => false,
            }
    })
}

/// Les règles sont-elles déjà chez l'outil par une ligne que l'utilisateur a écrite lui-même
/// (`ensure` n'en note alors rien) : l'import dans CLAUDE.md, la valeur dans opencode.json ?
fn rules_wired_by_hand(paths: &Paths, tool: &str, file: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    match tool {
        "claude" => {
            let imports = import_lines(paths, &paths.agents);
            text.lines()
                .any(|line| imports.iter().any(|import| line.trim() == import))
        }
        "opencode" => serde_json::from_str::<Value>(&text).is_ok_and(|config| {
            let rules = paths.rules().display().to_string();
            config["instructions"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(&rules)))
        }),
        _ => false,
    }
}

/// Ce que l'entrée de règles a écrit est-il encore dans le fichier de l'outil ? La
/// synchronisation suivante le remet (`wiring_drift`) : d'ici là, un fichier ou un bloc effacé
/// ne doit pas rester annoncé comme écrit.
fn rules_still_there(entry: &Entry) -> bool {
    let text = || std::fs::read_to_string(entry.path()).unwrap_or_default();
    match entry {
        Entry::Import { text: import, .. } => import
            .lines()
            .nth(1)
            .is_some_and(|line| text().lines().any(|found| found.trim() == line)),
        Entry::Block { .. } => find_block(&text()).is_some(),
        Entry::File { path, .. } | Entry::SubagentFile { path, .. } => path.is_file(),
        Entry::JsonArray { key, value, .. } => {
            serde_json::from_str::<Value>(&text()).is_ok_and(|config| {
                config[key.as_str()]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(value)))
            })
        }
        Entry::Link { path, target, .. } => link::is_link(path) && same_target(path, target),
        // La copie sans serveurs est à McpHub, pas à Claude Code : effacée, elle est refaite.
        Entry::ClaudePlugin { path, sha256, .. } => plugin_servers::delivery_in_place(path, sha256),
        Entry::DenyRule { .. } | Entry::CodexSetting { .. } => true,
    }
}

/// Les règles chez un outil branché : ce que McpHub a écrit, et ce que l'outil dit en lire.
fn rules_content(paths: &Paths, manifest: &Manifest, tool: &str) -> Content {
    let with_claude = manifest.tools.iter().any(|t| t == "claude");
    let reading = coverage::rules(tool, with_claude);
    let written = rules_entry(&manifest.entries, tool).map(|entry| entry.path().to_path_buf());
    let file = written.clone().or_else(|| rules_file(paths, tool));
    let location = file.as_deref().map(|path| display(paths, path));
    let source = Some(reading.source).filter(|source| !source.is_empty());
    let content = |state, detail: Option<String>, action: Option<&str>| Content {
        kind: "rules",
        state,
        location: location.clone(),
        detail,
        action: action.map(String::from),
        source,
    };
    if !paths.rules().is_file() {
        return content(
            State::Empty,
            Some(format!(
                "No rules yet: write them in {}.",
                display(paths, &paths.rules())
            )),
            None,
        );
    }
    if previous_wiring() && matches!(tool, "gemini" | "windsurf") {
        let kept = if tool == "gemini" {
            "McpHub keeps the import line there, which Gemini CLI refuses because it leaves ~/.gemini"
        } else {
            "McpHub writes no rules for Devin there"
        };
        return content(
            State::NotWritten,
            Some(format!(
                "Your agents folder is still at {}, which MemoryPilot also syncs with its own wiring: {}. Once the folder is in the McpHub folder, your rules are written as a block this tool reads.",
                display(paths, &paths.agents),
                kept
            )),
            Some("Run McpHub agents move."),
        );
    }
    if let Some(entry) = rules_entry(&manifest.entries, tool) {
        if matches!(entry, Entry::Import { .. }) && tool != "claude" {
            return content(
                State::NotWritten,
                Some("Still wired the way a previous version did it, which this tool does not read. The next sync rewrites it: use Sync now.".into()),
                None,
            );
        }
        if !rules_still_there(entry) {
            return content(
                State::NotWritten,
                Some("McpHub wrote this, and it is no longer there. The next sync puts it back: use Sync now.".into()),
                None,
            );
        }
    }
    if written.is_none() {
        if file
            .as_deref()
            .is_some_and(|file| rules_wired_by_hand(paths, tool, file))
        {
            return content(
                reading.state,
                Some("Already wired by a line you wrote yourself: McpHub left it as it is.".into()),
                reading.action,
            );
        }
        return content(
            State::NotWritten,
            Some("McpHub left this file alone: its place is taken, its block was edited by hand, or it cannot be written. Run McpHub agents setup to see the reason.".into()),
            None,
        );
    }
    let size = file
        .as_deref()
        .and_then(|file| std::fs::metadata(file).ok())
        .map(|meta| meta.len())
        .unwrap_or(0);
    // « Codex reads AGENTS.override.md if it exists. Otherwise, Codex reads AGENTS.md. Codex
    // uses only the first non-empty file at this level. » (même page).
    let overridden = paths.codex.join("AGENTS.override.md");
    if tool == "codex" && std::fs::metadata(&overridden).is_ok_and(|meta| meta.len() > 0) {
        return content(
            State::Unconfirmed,
            Some(format!(
                "{} exists: Codex reads it instead of AGENTS.md, where your rules are.",
                display(paths, &overridden)
            )),
            Some("Remove AGENTS.override.md, or copy your rules into it."),
        );
    }
    if tool == "codex" && size > coverage::CODEX_MAX_BYTES {
        return content(
            State::Unconfirmed,
            Some(format!(
                "This file is {} KiB. Codex stops reading instructions once they reach 32 KiB, unless project_doc_max_bytes is raised in its config.toml.",
                size.div_ceil(1024)
            )),
            Some("Shorten your rules, or raise project_doc_max_bytes in Codex."),
        );
    }
    content(reading.state, reading.detail, reading.action)
}

/// Les noms de `links`, les cinq premiers puis le compte du reste.
fn link_names(links: &[(&Path, &Path)]) -> String {
    let mut names: Vec<String> = links
        .iter()
        .take(5)
        .filter_map(|(path, _)| path.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .collect();
    if links.len() > names.len() {
        names.push(format!("and {} more", links.len() - names.len()));
    }
    names.join(", ")
}

/// Les skills chez un outil branché : les liens voulus (`wanted`) là où l'outil les lit, et
/// ceux qui y sont vraiment. Le manifeste ne suffit pas : il oublie un lien dont le nom est
/// pris ou que quelqu'un a fait pointer ailleurs.
fn skills_content(paths: &Paths, manifest: &Manifest, wanted: &[Entry], tool: &str) -> Content {
    let with_claude = manifest.tools.iter().any(|t| t == "claude");
    let shared = shared_skills_needed(&manifest.tools);
    let through_claude = tool == "cursor" && with_claude && !shared;
    let reading = coverage::skills(tool, through_claude);
    let (owner, folder) = if tool == "claude" || through_claude {
        ("claude", paths.claude.join("skills"))
    } else {
        (SHARED_SKILLS, paths.home.join(".agents").join("skills"))
    };
    // Un seul lien par nom, le premier voulu, comme `ensure` les pose.
    let mut links: Vec<(&Path, &Path)> = Vec::new();
    for entry in wanted {
        if let Entry::Link {
            tool, path, target, ..
        } = entry
        {
            if tool == owner
                && path.starts_with(&folder)
                && !links.iter().any(|(known, _)| *known == path.as_path())
            {
                links.push((path, target));
            }
        }
    }
    let (in_place, absent): (Vec<_>, Vec<_>) = links
        .iter()
        .partition(|(path, target)| link::is_link(path) && same_target(path, target));
    let linked = in_place.len();
    let location = Some(display(paths, &folder));
    let source = Some(reading.source).filter(|source| !source.is_empty());
    if links.is_empty() {
        let nothing = list_skills(paths).is_empty();
        return Content {
            kind: "skills",
            state: if nothing {
                State::Empty
            } else {
                State::NotWritten
            },
            location,
            detail: Some(if nothing {
                "No skill in the agents folder yet.".to_string()
            } else {
                "No link written: the tool already has these skills in its own folder.".to_string()
            }),
            action: None,
            source,
        };
    }
    if !absent.is_empty() {
        let (gone, taken): (Vec<_>, Vec<_>) = absent
            .into_iter()
            .partition(|(path, _)| std::fs::symlink_metadata(path).is_err());
        let mut detail = format!("{} of {} skills linked.", linked, links.len());
        if !gone.is_empty() {
            detail.push_str(&format!(
                " Missing, put back by the next sync (use Sync now): {}.",
                link_names(&gone)
            ));
        }
        if !taken.is_empty() {
            detail.push_str(&format!(
                " Not linked, the name is taken there by something McpHub did not write: {}. McpHub leaves it alone: rename or remove it, then use Sync now.",
                link_names(&taken)
            ));
        }
        return Content {
            kind: "skills",
            state: State::NotWritten,
            location,
            detail: Some(detail),
            action: None,
            source,
        };
    }
    let mut detail = format!(
        "{} {} linked.",
        linked,
        if linked == 1 { "skill" } else { "skills" }
    );
    if let Some(note) = &reading.detail {
        detail = format!("{} {}", detail, note);
    }
    if tool == "cursor" && with_claude && shared {
        // Cursor lit `~/.agents/skills` et, par compatibilité, `~/.claude/skills` : les deux
        // jeux de liens existent dès qu'un autre outil a besoin du premier.
        detail.push_str(
            " Cursor also reads the links of ~/.claude/skills: it may list each skill twice.",
        );
    }
    Content {
        kind: "skills",
        state: reading.state,
        location,
        detail: Some(detail),
        action: reading.action.map(String::from),
        source,
    }
}

/// Les plugins chez un outil branché. `None` quand le dossier des agents n'en a aucun.
fn plugins_content(paths: &Paths, manifest: &Manifest, tool: &str) -> Option<Content> {
    let known = plugins::list(&paths.plugins());
    if known.is_empty() {
        return None;
    }
    let with_claude = manifest.tools.iter().any(|t| t == "claude");
    let reading = coverage::plugins(tool, with_claude);
    let installed = manifest
        .entries
        .iter()
        .filter(|entry| matches!(entry, Entry::ClaudePlugin { .. }))
        .count();
    let local = paths.home.join(".cursor/plugins/local");
    let linked = manifest
        .entries
        .iter()
        .filter(
            |entry| matches!(entry, Entry::Link { tool, path, target, .. } if tool == "cursor" && path.starts_with(&local) && link::is_link(path) && same_target(path, target)),
        )
        .count();
    let variants = known
        .iter()
        .filter(|plugin| plugin.cursor_dir.is_some())
        .count();
    let source = Some(reading.source).filter(|source| !source.is_empty());
    let content =
        |state, location: Option<String>, detail: Option<String>, action: Option<&str>| Content {
            kind: "plugins",
            state,
            location,
            detail,
            action: action.map(String::from),
            source,
        };
    let missing = |written: usize, wanted: usize| {
        Some(format!(
            "{} of {} in place: the rest could not be installed (see the errors of the last sync).",
            written, wanted
        ))
    };
    // Avec Claude Code branché, Cursor ne reçoit rien à lui : il importe ses plugins.
    let from_claude = tool == "claude" || (tool == "cursor" && with_claude);
    let legacy = previous_wiring();
    let with_skills = |plugin: &&plugins::Plugin| !list_plugin_skills(&plugin.dir).is_empty();
    // Les plugins dont Cursor liste les skills deux fois : livrés aussi à un autre outil.
    let twice = known
        .iter()
        .filter(with_skills)
        .filter(|plugin| plugin_skills_twice(&manifest.tools, plugin.cursor_dir.is_some(), legacy))
        .count();
    // À l'ancien emplacement, les skills d'un plugin à variante Cursor ne sont liés nulle part.
    let withheld = legacy
        && known
            .iter()
            .filter(with_skills)
            .any(|plugin| plugin.cursor_dir.is_some());
    let mut found = match tool {
        _ if from_claude => {
            let location = Some(format!(
                "Claude Code marketplace {}",
                plugins::marketplace_id(&paths.plugins())
            ));
            if installed < known.len() {
                content(
                    State::NotWritten,
                    location,
                    missing(installed, known.len()),
                    None,
                )
            } else {
                content(reading.state, location, reading.detail, reading.action)
            }
        }
        "cursor" if variants == 0 => content(
            State::Unsupported,
            None,
            Some("None of your plugins has a Cursor variant (a cursor/ folder): only their skills are linked, as skills.".into()),
            None,
        ),
        "cursor" if linked < variants => content(
            State::NotWritten,
            Some(display(paths, &local)),
            missing(linked, variants),
            None,
        ),
        "cursor" => content(
            reading.state,
            Some(display(paths, &local)),
            reading.detail,
            reading.action,
        ),
        _ if withheld => content(
            State::NotWritten,
            None,
            Some(format!(
                "McpHub delivers plugins to Claude Code and Cursor only, and links their skills here as skills. Your agents folder is still at {}, which MemoryPilot also syncs with its own wiring: there, the skills of a plugin that has a Cursor variant are not linked.",
                display(paths, &paths.agents)
            )),
            Some("Run McpHub agents move."),
        ),
        _ => content(reading.state, None, reading.detail, reading.action),
    };
    if tool == "cursor" && twice > 0 {
        let note = format!(
            "Cursor also reads ~/.agents/skills, where the skills of {} of your plugins are linked for your other tools: it may list those skills twice.",
            twice
        );
        found.detail = Some(match found.detail.take() {
            Some(detail) => format!("{} {}", detail, note),
            None => note,
        });
    }
    Some(found)
}

/// Les réglages imposés chez Claude Code ou Codex. `None` pour un autre outil, et quand le
/// fichier source n'en liste aucun pour lui. Le détail par réglage est dans `enforced_state`.
fn enforced_content(enforced: &EnforcedState, tool: &str) -> Option<Content> {
    // Claude Code : `permissions.deny` de `~/.claude/settings.json`
    // (code.claude.com/docs/en/permissions). Codex : `mcp_servers.<id>.enabled`,
    // `disabled_tools` et `plugins.<id>.enabled` de `config.toml`
    // (developers.openai.com/codex/config-reference).
    let (file, states, source): (&str, Vec<&str>, &'static str) = match tool {
        "claude" => (
            &enforced.file,
            enforced.deny.iter().map(|rule| rule.state).collect(),
            "https://code.claude.com/docs/en/permissions",
        ),
        "codex" => (
            &enforced.codex.file,
            enforced
                .codex
                .settings
                .iter()
                .map(|row| row.state)
                .collect(),
            "https://developers.openai.com/codex/config-reference",
        ),
        _ => return None,
    };
    if states.is_empty() {
        return None;
    }
    let in_place = states
        .iter()
        .filter(|state| matches!(**state, "applied" | "adopted"))
        .count();
    let all = in_place == states.len();
    Some(Content {
        kind: "enforced",
        state: if all {
            State::Documented
        } else {
            State::NotWritten
        },
        location: Some(file.to_string()),
        detail: Some(format!(
            "{} of {} enforced {} in place{}",
            in_place,
            states.len(),
            if states.len() == 1 {
                "setting"
            } else {
                "settings"
            },
            if all {
                "."
            } else {
                ": see Enforced settings for each one."
            }
        )),
        action: None,
        source: Some(source),
    })
}

/// Les sous-agents chez un outil branché. `None` quand le dossier n'en contient aucun.
fn subagents_content(paths: &Paths, manifest: &Manifest, tool: &str) -> Option<Content> {
    let known = subagents::list(&paths.agents);
    if known.is_empty() {
        return None;
    }
    let reading = coverage::subagents(tool);
    let source = Some(reading.source).filter(|source| !source.is_empty());
    let location = match tool {
        "claude" => Some(display(paths, &paths.claude.join("agents"))),
        "cursor" => Some(display(paths, &paths.home.join(".cursor/agents"))),
        _ => None,
    };
    if !matches!(tool, "claude" | "cursor") {
        return Some(Content {
            kind: "subagents",
            state: reading.state,
            location: None,
            detail: reading.detail,
            action: reading.action.map(String::from),
            source,
        });
    }
    let written = manifest
        .entries
        .iter()
        .filter(|entry| {
            matches!(entry, Entry::SubagentFile { tool: t, path, .. } if t == tool && path.is_file())
        })
        .count();
    let (state, detail) = if written < known.len() {
        (
            State::NotWritten,
            Some(format!(
                "{} of {} in place: the rest could not be written (file already exists or edited by hand).",
                written,
                known.len()
            )),
        )
    } else {
        (reading.state, reading.detail)
    };
    Some(Content {
        kind: "subagents",
        state,
        location,
        detail,
        action: reading.action.map(String::from),
        source,
    })
}

/// Ce qu'un outil branché reçoit, par type de contenu : règles et skills toujours, sous-agents,
/// plugins et réglages imposés quand il y en a. `wanted` : le branchement voulu (`desired`).
fn tool_contents(
    paths: &Paths,
    manifest: &Manifest,
    wanted: &[Entry],
    enforced: Option<&EnforcedState>,
    tool: &str,
) -> Vec<Content> {
    let mut contents = vec![
        rules_content(paths, manifest, tool),
        skills_content(paths, manifest, wanted, tool),
    ];
    contents.extend(subagents_content(paths, manifest, tool));
    contents.extend(plugins_content(paths, manifest, tool));
    contents.extend(enforced.and_then(|enforced| enforced_content(enforced, tool)));
    contents
}

/// Une ligne par réserve qui demande un geste, pour la ligne de commande.
fn caveat_lines(tool: &str, contents: &[Content]) -> Vec<String> {
    contents
        .iter()
        .filter(|content| content.needs_attention())
        .map(|content| {
            let mut line = format!(
                "{}, {}: {}.",
                tool_name(tool),
                content.kind,
                content.state.label()
            );
            for part in [&content.detail, &content.action].into_iter().flatten() {
                line.push(' ');
                line.push_str(part);
            }
            line
        })
        .collect()
}

/// Vrai quand ce client MCP (`clientInfo.name`) est un outil branché à qui McpHub livre les
/// skills sur disque : il n'a pas à les demander au hub. Faux pour l'application Claude, un
/// client inconnu, un outil non branché, ou sans manifeste lisible.
pub fn client_reads_skills_on_disk(client: &str) -> bool {
    let Some(tool) = coverage::tool_of_client(client) else {
        return false;
    };
    let wired = Paths::from_env()
        .and_then(|paths| load_manifest(&paths).ok().flatten())
        .is_some_and(|manifest| manifest.tools.iter().any(|wired| wired == tool));
    wired && coverage::skills(tool, false).state != State::Unsupported
}

pub fn dashboard_error_category(line: &str) -> &'static str {
    if line.contains("claude command not found") {
        "Claude Code executable not found"
    } else {
        "Previous synchronization error"
    }
}

/// Read only manifest and installation metadata for the landing page. In
/// particular, do not traverse third-party content or calculate agent costs here.
pub fn dashboard_summary() -> Result<Value, String> {
    let paths = Paths::from_env().ok_or("Cannot find home directory")?;
    let manifest = load_manifest(&paths).map_err(|_| "Cannot read the agent manifest")?;
    let wired = manifest
        .as_ref()
        .map(|record| record.tools.as_slice())
        .unwrap_or_default();
    let health = sync_health();
    let historic = if health.is_null() {
        recent_errors(20)
            .into_iter()
            .map(|line| dashboard_error_category(&line))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let tools=TOOLS.iter().map(|(id,name)|json!({
        "id":id,"name":name,"wired":wired.iter().any(|key|key==id),"detected":detected(&paths,id)
    })).collect::<Vec<_>>();
    Ok(json!({"tools":tools,"sync_health":health,"sync_errors":historic}))
}

/// Tous les outils connus : branchés (lus dans le manifeste) ou non, détectés ou non, avec
/// la détection de `agents setup`. Le booléen est faux tant qu'aucun manifeste n'existe ; un
/// manifeste illisible est une erreur.
pub fn tools_state() -> Result<(bool, Vec<ToolState>), String> {
    let paths = Paths::from_env().ok_or("Cannot find home directory")?;
    let manifest = load_manifest(&paths)?;
    let wired = manifest
        .as_ref()
        .map(|manifest| manifest.tools.as_slice())
        .unwrap_or_default();
    let enforced = enforced_state().ok();
    let wanted = desired(&paths, wired);
    Ok((
        manifest.is_some(),
        TOOLS
            .iter()
            .map(|(id, name)| {
                let is_wired = wired.iter().any(|tool| tool == id);
                ToolState {
                    id,
                    name,
                    wired: is_wired,
                    detected: detected(&paths, id),
                    contents: match &manifest {
                        Some(manifest) if is_wired => {
                            tool_contents(&paths, manifest, &wanted, enforced.as_ref(), id)
                        }
                        _ => Vec::new(),
                    },
                }
            })
            .collect(),
    ))
}

/// Où en est une règle imposée chez son client.
#[derive(Debug, Clone, PartialEq)]
pub struct EnforcedRule {
    pub rule: String,
    /// `applied` (posée par McpHub), `adopted` (déjà là, écrite à la main), `missing` (pas
    /// dans le fichier du client) ou `error`.
    pub state: &'static str,
    pub detail: Option<String>,
}

/// Les réglages imposés à Claude Code : le fichier source et l'état de chaque règle.
#[derive(Debug, Clone, PartialEq)]
pub struct EnforcedState {
    pub source: String,
    pub source_error: Option<String>,
    /// Faux à l'ancien emplacement du dossier, où rien n'est posé.
    pub available: bool,
    pub wired: bool,
    /// Le fichier de réglages du client, et le même tel qu'il est montré (`~/...`).
    pub path: PathBuf,
    pub file: String,
    pub file_error: Option<String>,
    pub deny: Vec<EnforcedRule>,
    pub codex: EnforcedCodex,
}

/// Où en est un réglage imposé à Codex : mêmes états qu'une règle de Claude Code. `missing`
/// vaut aussi pour un serveur ou un plugin que le fichier de Codex ne décrit pas.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexRow {
    pub setting: codex::Setting,
    pub state: &'static str,
    pub detail: Option<String>,
}

/// Les réglages imposés à Codex : son fichier et l'état de chaque réglage.
#[derive(Debug, Clone, PartialEq)]
pub struct EnforcedCodex {
    pub wired: bool,
    pub path: PathBuf,
    pub file: String,
    pub file_error: Option<String>,
    pub settings: Vec<CodexRow>,
}

/// Détail d'une règle de la source qui attend la prochaine synchronisation.
pub const NEXT_SYNC: &str = "Added at the next sync.";

/// L'état des réglages de Codex du fichier source, lu dans le manifeste et son fichier.
fn codex_rows(
    state: &mut EnforcedCodex,
    available: bool,
    wanted: &[codex::Setting],
    manifest: &Manifest,
) {
    if wanted.is_empty() {
        return;
    }
    let text = match codex::read_config(&state.path) {
        Ok(text) => text,
        Err(error) => {
            state.file_error = Some(error);
            None
        }
    };
    let adopted = |wanted: &codex::Setting| {
        manifest.entries.iter().find_map(|entry| match entry {
            Entry::CodexSetting {
                path,
                setting,
                adopted,
                ..
            } if *path == state.path && setting == wanted => Some(*adopted),
            _ => None,
        })
    };
    let mut rows: Vec<CodexRow> = Vec::new();
    for setting in wanted {
        let found = match &text {
            Some(text) => codex::find(text, setting),
            None => Ok(codex::Found::NoTarget),
        };
        let (kind, detail) = if let Err(reason) = setting.check() {
            ("error", Some(reason))
        } else if rows.iter().any(|row| row.setting == *setting) {
            (
                "error",
                Some("Written twice in the source file.".to_string()),
            )
        } else if let Some(error) = &state.file_error {
            ("error", Some(error.clone()))
        } else {
            match found {
                Err(reason) => ("error", Some(format!("{} {}", state.file, reason))),
                Ok(codex::Found::On) => match adopted(setting) {
                    Some(false) => ("applied", None),
                    _ => ("adopted", None),
                },
                Ok(_) if !available => (
                    "missing",
                    Some("The agents folder is still at ~/.MemoryPilot/agents: run McpHub agents move first.".to_string()),
                ),
                Ok(_) if !state.wired => (
                    "missing",
                    Some("Codex is not connected: run McpHub agents setup --tools codex.".to_string()),
                ),
                Ok(codex::Found::NoTarget) => (
                    "missing",
                    Some(format!(
                        "Codex has no {} in {}: nothing to disable. McpHub disables it once it is there.",
                        setting.target(),
                        state.file
                    )),
                ),
                Ok(codex::Found::Off) => ("missing", Some(NEXT_SYNC.to_string())),
            }
        };
        rows.push(CodexRow {
            setting: setting.clone(),
            state: kind,
            detail,
        });
    }
    state.settings = rows;
}

/// L'état des réglages imposés, lu dans le fichier source, le manifeste et le fichier de
/// réglages de chaque client. Ne fait que lire.
pub fn enforced_state() -> Result<EnforcedState, String> {
    let paths = Paths::from_env().ok_or("Cannot find home directory")?;
    let manifest = load_manifest(&paths).ok().flatten().unwrap_or_default();
    let path = claude_settings(&paths);
    let mut state = EnforcedState {
        source: display(&paths, &enforced::source_path(&paths.agents)),
        source_error: None,
        available: enforced_available(),
        wired: manifest.tools.iter().any(|tool| tool == "claude"),
        file: display(&paths, &path),
        path: path.clone(),
        file_error: None,
        deny: Vec::new(),
        codex: EnforcedCodex {
            wired: manifest.tools.iter().any(|tool| tool == "codex"),
            file: display(&paths, &codex_config(&paths)),
            path: codex_config(&paths),
            file_error: None,
            settings: Vec::new(),
        },
    };
    let source = match enforced::read_source(&paths.agents) {
        Ok(source) => source,
        Err(error) => {
            state.source_error = Some(error);
            return Ok(state);
        }
    };
    codex_rows(&mut state.codex, state.available, &source.codex, &manifest);
    if source.claude_deny.is_empty() {
        return Ok(state);
    }
    let present = match enforced::read_settings(&path) {
        Ok(found) => found.map(|(_, rules)| rules).unwrap_or_default(),
        Err(error) => {
            state.file_error = Some(error);
            Vec::new()
        }
    };
    let adopted = |rule: &String| {
        manifest.entries.iter().find_map(|entry| match entry {
            Entry::DenyRule {
                path: noted_path,
                value,
                adopted,
                ..
            } if *noted_path == path && value == rule => Some(*adopted),
            _ => None,
        })
    };
    let mut seen: Vec<&String> = Vec::new();
    for rule in &source.claude_deny {
        let (kind, detail) = if let Err(reason) = enforced::check_rule(rule) {
            ("error", Some(reason))
        } else if seen.contains(&rule) {
            (
                "error",
                Some("Written twice in the source file.".to_string()),
            )
        } else if let Some(error) = &state.file_error {
            ("error", Some(error.clone()))
        } else if present.contains(rule) {
            match adopted(rule) {
                Some(false) => ("applied", None),
                _ => ("adopted", None),
            }
        } else if !state.available {
            (
                "missing",
                Some("The agents folder is still at ~/.MemoryPilot/agents: run McpHub agents move first.".to_string()),
            )
        } else if !state.wired {
            (
                "missing",
                Some(
                    "Claude Code is not connected: run McpHub agents setup --tools claude."
                        .to_string(),
                ),
            )
        } else {
            ("missing", Some(NEXT_SYNC.to_string()))
        };
        seen.push(rule);
        state.deny.push(EnforcedRule {
            rule: rule.clone(),
            state: kind,
            detail,
        });
    }
    Ok(state)
}

/// Les `max` dernières lignes d'erreur du journal de synchronisation, de la plus ancienne à
/// la plus récente. Seule la fin du journal est lue.
pub fn recent_errors(max: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL_BYTES: u64 = 64 * 1024;
    let Some(path) = layout::path(layout::Area::Logs, SYNC_LOG) else {
        return Vec::new();
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = size.saturating_sub(TAIL_BYTES);
    let mut tail = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut tail).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&tail);
    // Une lecture qui commence au milieu du fichier commence au milieu d'une ligne.
    let mut errors: Vec<String> = text
        .lines()
        .skip(usize::from(start > 0))
        .filter(|line| line.contains(" sync error: "))
        .map(String::from)
        .collect();
    let keep = errors.len().saturating_sub(max);
    errors.drain(..keep);
    errors
}

/// Ce qu'un débranchement a retiré : les outils retirés, ceux qui restent branchés, et le
/// compte rendu.
struct Unwired {
    removed: Vec<String>,
    remaining: Vec<String>,
    report: Report,
}

/// Le débranchement de `agents uninstall` : retire ce que le manifeste liste pour les outils
/// demandés (tous sans `--tools`). `None` quand il n'y a pas de manifeste : rien à retirer.
fn uninstall_run(paths: &Paths, args: &[String]) -> Result<Option<Unwired>, WiringRefusal> {
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let unreadable = |e: String| {
        refusal(
            1,
            format!("Unreadable manifest, not modifying anything: {}", e),
        )
    };
    let Some(manifest) = load_manifest(paths).map_err(unreadable)? else {
        return Ok(None);
    };
    let removed = parse_tools(args)
        .map_err(|e| refusal(2, e))?
        .unwrap_or_else(|| manifest.tools.clone());
    let remaining: Vec<String> = manifest
        .tools
        .iter()
        .filter(|t| !removed.contains(t))
        .cloned()
        .collect();
    let shared_needed = shared_skills_needed(&remaining);
    let goes = |e: &Entry| {
        if e.tool() == SHARED_SKILLS {
            !shared_needed
        } else {
            removed.iter().any(|t| t == e.tool())
        }
    };
    let mut ctx = Ctx {
        paths,
        dry_run,
        report: Report::default(),
    };
    let mut entries = Vec::new();
    for entry in &manifest.entries {
        if !goes(entry) || !ctx.remove(entry) {
            entries.push(entry.clone());
        }
    }
    if manifest
        .entries
        .iter()
        .any(|e| matches!(e, Entry::ClaudePlugin { .. }))
    {
        ctx.drop_marketplace_if_unused(&entries);
    }
    // Ce dont les outils restants ont besoin peut changer avec celui qu'on retire (Cursor
    // retrouve sa variante de plugin quand Claude Code part) : une empreinte vide fait
    // réconcilier à la synchronisation suivante.
    let inputs = String::new();
    let updated = Manifest {
        tools: remaining.clone(),
        inputs,
        entries,
        ..manifest
    };
    if !dry_run {
        if let Err(e) = save_manifest(paths, &updated) {
            ctx.fail(e);
        }
    }
    Ok(Some(Unwired {
        removed,
        remaining,
        report: ctx.report,
    }))
}

/// Point d'entrée de `agents uninstall [--tools a,b] [--dry-run]`.
pub fn uninstall_agents(args: &[String]) -> i32 {
    let Some(paths) = Paths::from_env() else {
        eprintln!("Cannot find home directory");
        return 1;
    };
    let (removed, report) = match uninstall_run(&paths, args) {
        Ok(Some(unwired)) => (unwired.removed, unwired.report),
        Ok(None) => {
            println!(
                "Nothing to remove: no {}",
                display(&paths, &paths.manifest())
            );
            return 0;
        }
        Err(refused) => {
            eprintln!("{}", refused.message);
            return refused.exit;
        }
    };
    for line in &report.done {
        println!("  ✓ {}", line);
    }
    for line in &report.skipped {
        println!("  - kept: {}", line);
    }
    for line in &report.errors {
        println!("  ✗ {}", line);
    }
    let names: Vec<&str> = removed.iter().map(|t| tool_name(t)).collect();
    println!(
        "Unwired: {}. {}/ and its content are kept.",
        if names.is_empty() {
            "nothing".to_string()
        } else {
            names.join(", ")
        },
        display(&paths, &paths.agents)
    );
    if report.errors.is_empty() {
        0
    } else {
        1
    }
}

/// `agents uninstall`, avec ce qu'il a fait : mêmes écritures que `uninstall_agents`. Sans
/// manifeste, rien n'est retiré et rien n'est branché.
pub fn uninstall_now(args: &[String]) -> Result<WiringOutcome, WiringRefusal> {
    let paths =
        Paths::from_env().ok_or_else(|| refusal(1, "Cannot find home directory".to_string()))?;
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let Some(unwired) = uninstall_run(&paths, args)? else {
        return Ok(WiringOutcome {
            dry_run,
            ..WiringOutcome::default()
        });
    };
    Ok(WiringOutcome {
        dry_run,
        created: false,
        removed: unwired.removed,
        tools: unwired.remaining,
        done: unwired.report.done,
        skipped: unwired.report.skipped,
        errors: unwired.report.errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l_etat_montre_le_fichier_ou_les_regles_sont_ecrites() {
        let home = std::env::temp_dir().join(format!("mcphub-sync-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = Paths {
            agents: home.join(".McpHub/agents"),
            claude: home.join(".claude"),
            codex: home.join(".codex"),
            gemini: home.join(".gemini"),
            opencode: home.join(".config/opencode"),
            hub_config: home.join(".McpHub/config.json"),
            home: home.clone(),
        };
        std::fs::create_dir_all(paths.agents.join("rules")).unwrap();
        std::fs::write(paths.rules(), "Be brief.\n").unwrap();
        let tools: Vec<String> = TOOLS.iter().map(|(id, _)| id.to_string()).collect();
        let wanted = desired(&paths, &tools);
        // `rules_file` (l'emplacement montré tant que rien n'est écrit) et `desired` (ce qui
        // est écrit) nomment le même fichier, pour chaque outil.
        for (tool, _) in TOOLS {
            let written = rules_entry(&wanted, tool).map(|entry| entry.path().to_path_buf());
            assert!(written.is_some(), "{} has no rules entry", tool);
            assert_eq!(written, rules_file(&paths, tool), "{}", tool);
        }
        assert_eq!(rules_file(&paths, "unknown"), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// Un dossier personnel jetable et ses chemins, sans rien lire de l'environnement.
    fn throwaway(name: &str) -> Paths {
        let home =
            std::env::temp_dir().join(format!("mcphub-sync-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        Paths {
            agents: home.join(".McpHub").join("agents"),
            claude: home.join(".claude"),
            codex: home.join(".codex"),
            gemini: home.join(".gemini"),
            opencode: home.join(".config").join("opencode"),
            hub_config: home.join(".McpHub").join("config.json"),
            home,
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    fn setup(paths: &Paths, args: &[String]) -> (Manifest, Report, bool) {
        setup_run(paths, args)
            .map_err(|refused| refused.message)
            .unwrap()
    }

    /// `agents setup`, la réparation que fait la synchronisation et `agents uninstall`, sur
    /// un dossier personnel jetable : avec des liens symboliques sous macOS et Linux, avec des
    /// jonctions (skills) et une copie générée (règles de Cline et de Roo Code) sous Windows.
    #[test]
    fn le_branchement_se_pose_se_repare_et_se_retire_sans_toucher_aux_skills() {
        let paths = throwaway("cycle");
        let home = paths.home.clone();
        let skills = paths.skills();
        // Espace, apostrophe, esperluette et lettres accentuées dans un nom de skill.
        for name in ["review", "notes d'été & co"] {
            std::fs::create_dir_all(skills.join(name).join("references")).unwrap();
            std::fs::write(skills.join(name).join("SKILL.md"), format!("# {}\n", name)).unwrap();
            std::fs::write(skills.join(name).join("references/more.md"), "more\n").unwrap();
        }
        std::fs::create_dir_all(paths.agents.join("rules")).unwrap();
        std::fs::write(paths.rules(), "Be brief.\n").unwrap();
        // Un lien que l'utilisateur avait fait lui-même, vers le bon dossier : adopté.
        let by_hand = home.join(".agents").join("skills").join("review");
        std::fs::create_dir_all(by_hand.parent().unwrap()).unwrap();
        link::create(&skills.join("review"), &by_hand).unwrap();

        let tools = args(&["--tools", "claude,codex,cline,roo"]);
        let (manifest, report, created) = setup(&paths, &tools);
        assert_eq!(report.errors, Vec::<String>::new());
        assert!(!created);
        let claude_link = paths.claude.join("skills").join("review");
        let accented = home.join(".agents").join("skills").join("notes d'été & co");
        for (path, name) in [(&claude_link, "review"), (&accented, "notes d'été & co")] {
            assert!(link::is_link(path), "{}", path.display());
            assert!(same_target(path, &skills.join(name)), "{}", path.display());
            assert_eq!(
                std::fs::read_to_string(path.join("references/more.md")).unwrap(),
                "more\n"
            );
        }
        assert!(manifest.entries.iter().any(
            |entry| matches!(entry, Entry::Link { path, adopted: true, .. } if *path == by_hand)
        ));
        // Les règles de Cline et de Roo Code : le fichier lié, ou sa copie générée là où un
        // fichier ne se lie pas.
        let copy = render_rules_copy("Be brief.\n", &display(&paths, &paths.rules()));
        for tool in ["cline", "roo"] {
            let file = rules_file(&paths, tool).unwrap();
            let entry = rules_entry(&manifest.entries, tool).unwrap();
            if link::FILE_LINKS {
                assert!(matches!(entry, Entry::Link { .. }), "{}", tool);
                assert!(same_target(&file, &paths.rules()), "{}", tool);
            } else {
                assert!(matches!(entry, Entry::File { .. }), "{}", tool);
                assert!(!link::is_link(&file), "{}", tool);
                assert_eq!(std::fs::read_to_string(&file).unwrap(), copy, "{}", tool);
            }
            assert!(rules_still_there(entry), "{}", tool);
        }
        assert!(!wiring_drift(&manifest.entries));

        // Un lien disparu est un écart, que la passe suivante répare.
        link::remove(&claude_link).unwrap();
        assert!(wiring_drift(&manifest.entries));
        let (manifest, report, _) = setup(&paths, &tools);
        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!(
            report.done,
            vec![format!("link {}", display(&paths, &claude_link))]
        );
        assert!(same_target(&claude_link, &skills.join("review")));
        assert!(!wiring_drift(&manifest.entries));

        // Un lien que quelqu'un a fait mener ailleurs n'est pas écrasé.
        let elsewhere = home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("SKILL.md"), "# theirs\n").unwrap();
        link::remove(&claude_link).unwrap();
        link::create(&elsewhere, &claude_link).unwrap();
        assert!(wiring_drift(&manifest.entries));
        let (manifest, report, _) = setup(&paths, &tools);
        assert_eq!(
            report.skipped,
            vec![format!(
                "{} (name already taken)",
                display(&paths, &claude_link)
            )]
        );
        assert!(same_target(&claude_link, &elsewhere));
        assert!(!manifest
            .entries
            .iter()
            .any(|entry| entry.path() == claude_link));
        link::remove(&claude_link).unwrap();
        let (_, report, _) = setup(&paths, &tools);
        assert_eq!(report.errors, Vec::<String>::new());
        assert!(same_target(&claude_link, &skills.join("review")));

        // Des règles modifiées arrivent chez Cline et Roo Code, par le lien ou par la copie.
        std::fs::write(paths.rules(), "Be brief.\nBe kind.\n").unwrap();
        let (_, report, _) = setup(&paths, &tools);
        assert_eq!(report.errors, Vec::<String>::new());
        for tool in ["cline", "roo"] {
            let text = std::fs::read_to_string(rules_file(&paths, tool).unwrap()).unwrap();
            assert!(
                text.ends_with("Be brief.\nBe kind.\n"),
                "{}: {}",
                tool,
                text
            );
        }

        let unwired = uninstall_run(&paths, &[])
            .map_err(|refused| refused.message)
            .unwrap()
            .unwrap();
        assert_eq!(unwired.report.errors, Vec::<String>::new());
        for gone in [
            claude_link.clone(),
            paths.claude.join("skills").join("notes d'été & co"),
            accented.clone(),
            rules_file(&paths, "cline").unwrap(),
            rules_file(&paths, "roo").unwrap(),
        ] {
            assert!(
                std::fs::symlink_metadata(&gone).is_err(),
                "{}",
                gone.display()
            );
        }
        // Le lien fait à la main reste, et aucun skill n'a perdu un fichier.
        assert!(same_target(&by_hand, &skills.join("review")));
        assert!(unwired
            .report
            .skipped
            .iter()
            .any(|line| line.ends_with("link was there before McpHub, left in place")));
        for name in ["review", "notes d'été & co"] {
            assert_eq!(
                std::fs::read_to_string(skills.join(name).join("SKILL.md")).unwrap(),
                format!("# {}\n", name)
            );
            assert!(skills.join(name).join("references/more.md").is_file());
        }
        assert_eq!(
            std::fs::read_to_string(paths.rules()).unwrap(),
            "Be brief.\nBe kind.\n"
        );
        assert!(elsewhere.join("SKILL.md").is_file());
        link::remove(&by_hand).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn la_copie_des_regles_nomme_sa_source_et_garde_les_regles_telles_quelles() {
        let copy = render_rules_copy("Be brief.\n", "~/.McpHub/agents/rules/AGENTS.md");
        assert_eq!(
            copy,
            "<!-- Generated from ~/.McpHub/agents/rules/AGENTS.md by McpHub: edit that file, not this copy. -->\n\nBe brief.\n"
        );
        assert_eq!(
            render_generated("cline", "r\n", "s"),
            render_rules_copy("r\n", "s")
        );
        assert_eq!(
            render_generated("roo", "r\n", "s"),
            render_rules_copy("r\n", "s")
        );
        assert_eq!(
            render_generated("cursor", "r\n", "s"),
            render_cursor_rule("r\n", "s")
        );
    }

    #[test]
    fn l_ecriture_atomique_ne_partage_pas_son_fichier_temporaire() {
        let dir = std::env::temp_dir().join(format!("mcphub-sync-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".manifest.json");
        // Le fichier temporaire d'une synchronisation de MemoryPilot en cours, sur le même fichier.
        let theirs = path.with_extension("mp-tmp");
        std::fs::write(&theirs, "half written by another process").unwrap();

        let tmp = temp_sibling(&path);
        assert_ne!(tmp, theirs);
        assert_eq!(
            tmp.parent(),
            path.parent(),
            "même dossier : le renommage reste atomique"
        );
        assert!(
            tmp.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(&format!("-{}", std::process::id())),
            "{}",
            tmp.display()
        );
        assert_ne!(tmp, temp_sibling(&dir.join("catalog.json")));

        assert_eq!(write_if_changed(&path, "{}\n"), Ok(true));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
        assert_eq!(
            write_if_changed(&path, "{}\n"),
            Ok(false),
            "contenu déjà là"
        );
        assert!(
            !tmp.exists(),
            "le fichier temporaire est renommé, pas laissé"
        );
        assert_eq!(
            std::fs::read_to_string(&theirs).unwrap(),
            "half written by another process",
            "celui de l'autre processus n'est ni écrasé ni renommé"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ajouter_puis_retirer_rend_le_fichier() {
        let text = import_text(Path::new("/h/.MemoryPilot/agents/rules/AGENTS.md"));
        for original in ["", "# Mine\n", "# Mine\n\n", "# Mine"] {
            let appended = append_text(original, &text);
            let start = appended.find(&text).unwrap();
            let restored = remove_span(&appended, start, start + text.len());
            let expected = if original.is_empty() {
                String::new()
            } else {
                "# Mine\n".to_string()
            };
            assert_eq!(restored, expected, "original {:?}", original);
        }
    }

    #[test]
    fn le_bloc_est_trouve_et_remplace_sur_place() {
        let block = render_block("rule one\n", "~/agents/rules/AGENTS.md");
        assert!(block.contains("Generated from ~/agents/rules/AGENTS.md by MemoryPilot"));
        let content = format!("# Top\n\n{}\n# Bottom\n", block);
        let (start, end) = find_block(&content).unwrap();
        assert_eq!(&content[start..end], block);
        assert_eq!(remove_span(&content, start, end), "# Top\n\n# Bottom\n");
    }

    #[test]
    fn les_modifications_json_gardent_le_reste_du_fichier() {
        let original = "{\n  \"theme\": \"x\",\n  \"instructions\": [\"a.md\"],\n  \"mcp\": {\"k\": [1, 2]}\n}\n";
        let added = json_array_add(original, "instructions", "/r/AGENTS.md").unwrap();
        assert!(
            added.starts_with(
                "{\n  \"theme\": \"x\",\n  \"instructions\": [\"a.md\", \"/r/AGENTS.md\"]"
            ),
            "{}",
            added
        );
        assert_eq!(
            json_array_remove(&added, "instructions", "/r/AGENTS.md").unwrap(),
            original
        );
        let no_key = "{\"theme\": \"x\"}\n";
        let added = json_array_add(no_key, "instructions", "/r").unwrap();
        let parsed: Value = serde_json::from_str(&added).unwrap();
        assert_eq!(parsed, json!({"instructions": ["/r"], "theme": "x"}));
        let removed = json_array_remove(&added, "instructions", "/r").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&removed).unwrap(),
            json!({"instructions": [], "theme": "x"})
        );
        let first = "{\"instructions\": [\"/r\", \"b\"]}";
        assert_eq!(
            json_array_remove(first, "instructions", "/r").unwrap(),
            "{\"instructions\": [\"b\"]}"
        );
        let empty = json_array_add("{}", "instructions", "/r").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&empty).unwrap(),
            json!({"instructions": ["/r"]})
        );
        assert!(json_array_add("{ // comment\n}", "instructions", "/r").is_none());
    }

    #[test]
    fn les_outils_inconnus_sont_refuses() {
        let args = vec!["--tools".to_string(), "claude,nope".to_string()];
        assert!(parse_tools(&args).is_err());
        let args = vec!["--tools=cursor,Codex".to_string()];
        assert_eq!(
            parse_tools(&args).unwrap(),
            Some(vec!["cursor".to_string(), "codex".to_string()])
        );
    }

    #[test]
    fn subagents_sync_adapt_protect_and_uninstall() {
        let root =
            std::env::temp_dir().join(format!("mcphub-sync-subagents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths {
            home: root.clone(),
            agents: root.join("agents"),
            claude: root.join(".claude"),
            codex: root.join(".codex"),
            gemini: root.join(".gemini"),
            opencode: root.join(".config/opencode"),
            hub_config: root.join(".McpHub/config.json"),
        };
        let sub_dir = paths.agents.join(subagents::DIR_NAME);
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::create_dir_all(root.join(".cursor/agents")).unwrap();

        let raw = "---\nname: checker\ndescription: Checks translations.\nmodel: composer-2.5[fast=false]\nreadonly: true\n---\n\nCheck all locales.\n";
        std::fs::write(sub_dir.join("checker.md"), raw).unwrap();
        // Existing identical file in Cursor must be adopted cleanly.
        std::fs::write(root.join(".cursor/agents/checker.md"), raw).unwrap();

        let tools = vec!["claude".to_string(), "cursor".to_string()];
        let mut ctx = Ctx {
            paths: &paths,
            dry_run: false,
            report: Report::default(),
        };
        let kept = ctx.reconcile(&[], &tools);
        assert!(ctx.report.errors.is_empty(), "{:?}", ctx.report.errors);
        assert!(ctx.report.skipped.is_empty(), "{:?}", ctx.report.skipped);

        let claude_file = paths.claude.join("agents/checker.md");
        let cursor_file = root.join(".cursor/agents/checker.md");
        assert!(claude_file.is_file());
        assert!(cursor_file.is_file());
        let claude_text = std::fs::read_to_string(&claude_file).unwrap();
        assert!(!claude_text.contains("composer-2.5"));
        assert!(claude_text.contains("disallowedTools: Edit, Write, NotebookEdit"));
        assert_eq!(std::fs::read_to_string(&cursor_file).unwrap(), raw);

        // Hand-edited target is protected on uninstall; untouched target is removed cleanly.
        std::fs::write(&cursor_file, "edited by hand\n").unwrap();
        let mut ctx2 = Ctx {
            paths: &paths,
            dry_run: false,
            report: Report::default(),
        };
        for entry in &kept {
            ctx2.remove(entry);
        }
        assert!(!claude_file.exists(), "untouched claude copy removed");
        assert!(cursor_file.is_file(), "hand-edited cursor copy preserved");
        assert!(ctx2
            .report
            .skipped
            .iter()
            .any(|s| s.contains("edited by hand")));

        let _ = std::fs::remove_dir_all(&root);
    }
}
