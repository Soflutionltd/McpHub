//! Les réglages imposés aux clients : ce que McpHub maintient dans le fichier de réglages d'un
//! outil, à partir d'un fichier source du dossier des agents.
//!
//! Le fichier source est `agents/enforced.json`, une section par client :
//!
//! ```json
//! {
//!   "claude": {
//!     "deny": ["mcp__Example_Server"]
//!   }
//! }
//! ```
//!
//! Les règles `deny` de la section `claude` sont reportées dans `permissions.deny` des
//! réglages utilisateur de Claude Code (`~/.claude/settings.json`). La section `codex` coupe
//! des serveurs MCP, des outils et des plugins dans `config.toml` de Codex : voir
//! `enforced_codex.rs`. Une section inconnue est gardée telle quelle quand le fichier est
//! réécrit. Fichier absent : rien à faire, rien d'écrit.
//!
//! Ce module tient le fichier source, la validation d'une règle et la modification du fichier
//! de réglages : celle-ci se fait sur le texte, pour que tout le reste du fichier (ordre des
//! clés, mise en page, fin de ligne finale) reste tel quel, et son résultat est comparé à la
//! même modification faite sur le JSON analysé. `sync.rs` décide de ce qui est posé ou retiré
//! et le note au manifeste.

use super::enforced_codex::{self as codex, Setting};
use super::sync::{json_string_end, json_value_end, skip_ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Nom du fichier source dans le dossier des agents.
pub const SOURCE_FILE: &str = "enforced.json";
const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const DENY: &str = "deny";
const PERMISSIONS: &str = "permissions";
/// Dossier des copies gardées d'un fichier de réglages, parmi les fichiers d'état.
const BACKUPS_DIR: &str = "enforced-backups";
/// Début du nom et extension de la copie gardée du fichier de réglages d'un client.
pub const CLAUDE_BACKUP: (&str, &str) = ("claude-settings-", "json");
pub const CODEX_BACKUP: (&str, &str) = ("codex-config-", "toml");

pub fn source_path(agents: &Path) -> PathBuf {
    agents.join(SOURCE_FILE)
}

// ─── Règles ──────────────────────────────────────────────────────────────

/// Une règle `deny` de Claude Code est-elle acceptable ? Seulement ce que sa documentation
/// dit : une règle vide n'en est pas une, et une règle `mcp__` avec des parenthèses est
/// ignorée au chargement du fichier.
pub fn check_rule(rule: &str) -> Result<(), String> {
    if rule.trim().is_empty() {
        return Err("A deny rule cannot be empty.".into());
    }
    if rule != rule.trim() || rule.chars().any(char::is_control) {
        return Err(
            "A deny rule cannot start or end with a space, nor hold a tab or a line break.".into(),
        );
    }
    if rule.starts_with("mcp__") && rule.contains(['(', ')']) {
        return Err(format!(
            "Claude Code ignores an mcp__ rule that has parentheses: \"{}\" would have no effect. Name the server (mcp__server) or one tool (mcp__server__tool) instead.",
            rule
        ));
    }
    Ok(())
}

// ─── Fichier source ──────────────────────────────────────────────────────

/// Le fichier source : le document entier, les règles `deny` de Claude Code dans l'ordre du
/// fichier, et les réglages de Codex.
#[derive(Debug, Default, PartialEq)]
pub struct Source {
    doc: Map<String, Value>,
    pub claude_deny: Vec<String>,
    pub codex: Vec<Setting>,
}

/// Lit le fichier source de `agents`. Absent : une source vide. Illisible ou d'une forme
/// inattendue : une erreur, et rien n'est alors posé ni retiré.
pub fn read_source(agents: &Path) -> Result<Source, String> {
    let path = source_path(agents);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Source::default()),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let wrong = |what: &str| format!("{}: {}", path.display(), what);
    let doc = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(doc)) => doc,
        Ok(_) => return Err(wrong("must be a JSON object with one section per client")),
        Err(e) => return Err(wrong(&format!("not valid JSON ({})", e))),
    };
    let claude_deny = match doc.get(CLAUDE) {
        None => Vec::new(),
        Some(Value::Object(section)) => match section.get(DENY) {
            None => Vec::new(),
            Some(Value::Array(rules)) => rules
                .iter()
                .map(|rule| rule.as_str().map(String::from))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(|| wrong("claude.deny must be a list of strings"))?,
            Some(_) => return Err(wrong("claude.deny must be a list of strings")),
        },
        Some(_) => return Err(wrong("claude must be an object")),
    };
    let codex = match doc.get(CODEX) {
        None => Vec::new(),
        Some(section) => codex::read_section(section).map_err(|what| wrong(&what))?,
    };
    Ok(Source {
        doc,
        claude_deny,
        codex,
    })
}

/// Écrit `rules` comme règles `deny` de Claude Code.
fn write_source(agents: &Path, mut source: Source, rules: Vec<String>) -> Result<(), String> {
    let mut section = take_section(&mut source.doc, CLAUDE);
    if rules.is_empty() {
        section.remove(DENY);
    } else {
        section.insert(DENY.into(), json!(rules));
    }
    store(agents, source.doc, CLAUDE, section)
}

/// La section `client` du document, sortie de celui-ci pour être modifiée.
fn take_section(doc: &mut Map<String, Value>, client: &str) -> Map<String, Value> {
    match doc.remove(client) {
        Some(Value::Object(section)) => section,
        _ => Map::new(),
    }
}

/// Écrit le fichier source avec `section` pour `client`. Une section vidée est retirée, et le
/// fichier supprimé quand plus rien n'y reste.
fn store(
    agents: &Path,
    mut doc: Map<String, Value>,
    client: &str,
    section: Map<String, Value>,
) -> Result<(), String> {
    let path = source_path(agents);
    if !section.is_empty() {
        doc.insert(client.into(), Value::Object(section));
    }
    if doc.is_empty() {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}: {}", path.display(), e)),
        };
    }
    let rendered = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    super::sync::write_if_changed(&path, &rendered).map(|_| ())
}

/// Un refus d'ajout ou de retrait : son code (`invalid`, `not_found`, `failed`) et son message.
pub type Refusal = (&'static str, String);

/// Ajoute une règle `deny` de Claude Code au fichier source. Rend la règle telle qu'elle est
/// notée (sans les blancs autour).
pub fn add_claude_deny(agents: &Path, rule: &str) -> Result<String, Refusal> {
    let rule = rule.trim();
    check_rule(rule).map_err(|message| ("invalid", message))?;
    let source = read_source(agents).map_err(|message| ("failed", message))?;
    if source.claude_deny.iter().any(|known| known == rule) {
        return Err(("invalid", format!("\"{}\" is already in the list.", rule)));
    }
    let mut rules = source.claude_deny.clone();
    rules.push(rule.to_string());
    write_source(agents, source, rules).map_err(|message| ("failed", message))?;
    Ok(rule.to_string())
}

/// Retire une règle `deny` de Claude Code du fichier source.
pub fn remove_claude_deny(agents: &Path, rule: &str) -> Result<String, Refusal> {
    let rule = rule.trim();
    let source = read_source(agents).map_err(|message| ("failed", message))?;
    if !source.claude_deny.iter().any(|known| known == rule) {
        return Err(("not_found", format!("\"{}\" is not in the list.", rule)));
    }
    let rules = source
        .claude_deny
        .iter()
        .filter(|known| *known != rule)
        .cloned()
        .collect();
    write_source(agents, source, rules).map_err(|message| ("failed", message))?;
    Ok(rule.to_string())
}

/// Ajoute (`add`) ou retire un réglage de Codex du fichier source.
pub fn edit_codex(agents: &Path, setting: &Setting, add: bool) -> Result<(), Refusal> {
    if add {
        setting.check().map_err(|message| ("invalid", message))?;
    }
    let mut source = read_source(agents).map_err(|message| ("failed", message))?;
    let known = source.codex.contains(setting);
    if add && known {
        return Err((
            "invalid",
            format!("The {} is already in the list.", setting.label()),
        ));
    }
    if !add && !known {
        return Err((
            "not_found",
            format!("The {} is not in the list.", setting.label()),
        ));
    }
    let mut section = take_section(&mut source.doc, CODEX);
    codex::edit_section(&mut section, setting, add);
    store(agents, source.doc, CODEX, section).map_err(|message| ("failed", message))
}

// ─── Fichier de réglages du client ───────────────────────────────────────

/// Ce que la pose d'une règle a dû créer dans le fichier de réglages, du moins au plus : le
/// retrait de la dernière règle le défait, pour rendre le fichier tel qu'il était.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Created {
    #[default]
    Nothing,
    /// Le tableau `deny` de `permissions`.
    Deny,
    /// L'objet `permissions` et son tableau `deny`.
    Permissions,
    /// Le fichier entier.
    File,
}

impl Created {
    pub fn is_nothing(&self) -> bool {
        *self == Created::Nothing
    }
}

/// Le fichier réellement écrit pour `path` : la cible d'un lien symbolique, sinon `path`.
pub fn real_path(path: &Path) -> Result<PathBuf, String> {
    let is_link = std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false);
    if !is_link {
        return Ok(path.to_path_buf());
    }
    path.canonicalize().map_err(|_| {
        format!(
            "{} is a symbolic link to a file that does not exist: not modified",
            path.display()
        )
    })
}

/// Le texte du fichier de réglages `path` et les règles de son `permissions.deny`. `None`
/// quand le fichier n'existe pas. Une erreur quand il est illisible, n'est pas du JSON, ou
/// que `permissions` ou `deny` n'ont pas le type attendu : rien n'y est alors écrit.
pub fn read_settings(path: &Path) -> Result<Option<(String, Vec<String>)>, String> {
    let real = real_path(path)?;
    let bytes = match std::fs::read(&real) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read ({})", path.display(), e)),
    };
    let wrong = |what: String| format!("{} {}: not modified", path.display(), what);
    let text = String::from_utf8(bytes).map_err(|_| wrong("is not UTF-8 text".into()))?;
    let root = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(root)) => root,
        Ok(_) => return Err(wrong("is not a JSON object".into())),
        Err(e) => return Err(wrong(format!("is not valid JSON ({})", e))),
    };
    let rules = match root.get(PERMISSIONS) {
        None => Vec::new(),
        Some(Value::Object(permissions)) => match permissions.get(DENY) {
            None => Vec::new(),
            Some(Value::Array(rules)) => rules
                .iter()
                .filter_map(|rule| rule.as_str().map(String::from))
                .collect(),
            Some(_) => {
                return Err(wrong(
                    "has a \"permissions.deny\" that is not a list".into(),
                ))
            }
        },
        Some(_) => return Err(wrong("has a \"permissions\" that is not an object".into())),
    };
    Ok(Some((text, rules)))
}

/// Écriture atomique de `content` dans `real`, qui garde les droits du fichier remplacé.
/// `expected` est le texte lu avant la modification (`None` : le fichier n'existait pas) : si
/// le fichier a changé depuis, rien n'est écrit.
pub fn write_settings(real: &Path, expected: Option<&str>, content: &str) -> Result<(), String> {
    let current = std::fs::read_to_string(real).ok();
    if current.as_deref() != expected {
        return Err(format!(
            "{} changed while it was being edited: not modified, the next sync tries again",
            real.display()
        ));
    }
    if let Some(parent) = real.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
    }
    let tmp = super::sync::temp_sibling(real);
    let written = std::fs::write(&tmp, content)
        .and_then(|()| match std::fs::metadata(real) {
            Ok(meta) => std::fs::set_permissions(&tmp, meta.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&tmp, real));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {}", real.display(), e));
    }
    Ok(())
}

/// Garde une copie horodatée du fichier de réglages d'un client avant sa première
/// modification par McpHub : `(prefix, extension)` nomme la copie ([`CLAUDE_BACKUP`],
/// [`CODEX_BACKUP`]). Rend le chemin de la copie quand elle vient d'être faite, `None` quand
/// une copie existe déjà.
pub fn backup_settings(real: &Path, name: (&str, &str)) -> Result<Option<PathBuf>, String> {
    backup_in(BACKUPS_DIR, real, name)
}

/// Comme [`backup_settings`], dans le dossier `folder` des fichiers d'état.
pub(super) fn backup_in(
    folder: &str,
    real: &Path,
    (prefix, extension): (&str, &str),
) -> Result<Option<PathBuf>, String> {
    let dir = super::layout::path(super::layout::Area::State, folder)
        .ok_or("Cannot find where to keep a copy of the settings file")?;
    let already = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with(prefix));
    if already {
        return Ok(None);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    let copy = dir.join(format!("{}{}.{}", prefix, super::backup_stamp(), extension));
    std::fs::copy(real, &copy).map_err(|e| format!("{}: {}", copy.display(), e))?;
    Ok(Some(copy))
}

// ─── Modification du texte JSON ──────────────────────────────────────────

/// Un membre d'objet ou un élément de tableau : son début (la clé, pour un objet), le début
/// et la fin de sa valeur.
pub(super) struct Span {
    pub(super) key: String,
    pub(super) start: usize,
    pub(super) value: usize,
    pub(super) end: usize,
}

/// Les membres du conteneur qui s'ouvre à `open`, et la position de sa fermeture.
pub(super) fn members(text: &str, open: usize) -> Option<(Vec<Span>, usize)> {
    let bytes = text.as_bytes();
    let is_object = bytes.get(open) == Some(&b'{');
    let mut out = Vec::new();
    let mut i = skip_ws(bytes, open + 1);
    loop {
        match bytes.get(i)? {
            b']' | b'}' => return Some((out, i)),
            b',' => i = skip_ws(bytes, i + 1),
            _ => {
                let start = i;
                let mut key = String::new();
                if is_object {
                    let end = json_string_end(bytes, i)?;
                    key = serde_json::from_str(&text[i..end]).ok()?;
                    i = skip_ws(bytes, end);
                    if bytes.get(i) != Some(&b':') {
                        return None;
                    }
                    i = skip_ws(bytes, i + 1);
                }
                let value = i;
                let mut end = json_value_end(bytes, value)?;
                while end > value && bytes[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
                out.push(Span {
                    key,
                    start,
                    value,
                    end,
                });
                i = skip_ws(bytes, end);
            }
        }
    }
}

/// La mise en page du fichier, reprise par ce qui y est ajouté.
pub(super) struct Style {
    /// Fin de ligne du fichier.
    pub(super) newline: &'static str,
    /// Un cran de retrait.
    pub(super) unit: String,
    /// Le fichier tient-il sur plusieurs lignes ? Un objet racine vide est rempli ainsi.
    multiline: bool,
}

/// Le retrait de la ligne qui contient `at`.
fn line_indent(text: &str, at: usize) -> &str {
    let line = text[..at].rfind('\n').map(|pos| pos + 1).unwrap_or(0);
    let rest = &text[line..at];
    let end = rest
        .find(|c: char| c != ' ' && c != '\t')
        .unwrap_or(rest.len());
    &rest[..end]
}

pub(super) fn style_of(text: &str, root: usize, root_members: &[Span]) -> Style {
    let unit = root_members
        .first()
        .map(|first| &text[root + 1..first.start])
        .filter(|lead| lead.contains('\n'))
        .map(|lead| lead.rsplit('\n').next().unwrap_or_default().to_string())
        .filter(|indent| !indent.is_empty())
        .unwrap_or_else(|| "  ".to_string());
    Style {
        newline: if text.contains("\r\n") { "\r\n" } else { "\n" },
        unit,
        multiline: root_members.is_empty() || text.trim_end().contains('\n'),
    }
}

/// Le tableau de `items` (déjà en JSON), ouvert sur une ligne de retrait `indent`.
fn render_array(items: &[String], indent: &str, style: &Style, multiline: bool) -> String {
    if !multiline {
        return format!("[{}]", items.join(", "));
    }
    let inner = format!("{}{}{}", style.newline, indent, style.unit);
    format!(
        "[{}{}{}{}]",
        inner,
        items.join(&format!(",{}", inner)),
        style.newline,
        indent
    )
}

/// Ajoute le membre `key` à l'objet ouvert à `open`. `render` reçoit le retrait de la ligne
/// du membre et dit si sa valeur s'écrit sur plusieurs lignes.
pub(super) fn insert_member(
    text: &str,
    (open, close): (usize, usize),
    spans: &[Span],
    key: &str,
    style: &Style,
    render: impl Fn(&str, bool) -> String,
) -> String {
    let name = format!("\"{}\"", key);
    match (spans.first(), spans.last()) {
        (Some(first), Some(last)) => {
            // Le blanc qui précède le premier membre : le même sépare le nouveau du dernier.
            let lead = &text[open + 1..first.start];
            let multiline = lead.contains('\n');
            let indent = lead.rsplit('\n').next().filter(|_| multiline).unwrap_or("");
            format!(
                "{},{}{}: {}{}",
                &text[..last.end],
                lead,
                name,
                render(indent, multiline),
                &text[last.end..]
            )
        }
        _ if style.multiline => {
            let outer = line_indent(text, open);
            let indent = format!("{}{}", outer, style.unit);
            format!(
                "{}{{{}{}{}: {}{}{}}}{}",
                &text[..open],
                style.newline,
                indent,
                name,
                render(&indent, true),
                style.newline,
                outer,
                &text[close + 1..]
            )
        }
        _ => format!(
            "{}{{{}: {}}}{}",
            &text[..open],
            name,
            render("", false),
            &text[close + 1..]
        ),
    }
}

pub(super) const UNSAFE_EDIT: &str = "could not be edited safely: not modified";

/// Ajoute `rules` à `permissions.deny` du texte JSON `text` (un objet, déjà validé par
/// [`read_settings`]), sans rien changer d'autre. Rend le nouveau texte et ce qu'il a fallu
/// créer.
pub fn deny_add(text: &str, rules: &[String]) -> Result<(String, Created), String> {
    let unsafe_edit = || UNSAFE_EDIT.to_string();
    let mut expected: Value = serde_json::from_str(text).map_err(|_| unsafe_edit())?;
    let list = expected
        .as_object_mut()
        .ok_or_else(unsafe_edit)?
        .entry(PERMISSIONS)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(unsafe_edit)?
        .entry(DENY)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(unsafe_edit)?;
    list.extend(rules.iter().map(|rule| json!(rule)));
    let items: Vec<String> = rules.iter().map(|rule| json!(rule).to_string()).collect();
    let root = skip_ws(text.as_bytes(), 0);
    let (root_members, root_close) = members(text, root).ok_or_else(unsafe_edit)?;
    let style = style_of(text, root, &root_members);
    let (updated, created) = match root_members.iter().find(|m| m.key == PERMISSIONS) {
        None => {
            let render = |indent: &str, multiline: bool| {
                if !multiline {
                    return format!(
                        "{{\"{}\": {}}}",
                        DENY,
                        render_array(&items, "", &style, false)
                    );
                }
                let inner = format!("{}{}", indent, style.unit);
                format!(
                    "{{{}{}\"{}\": {}{}{}}}",
                    style.newline,
                    inner,
                    DENY,
                    render_array(&items, &inner, &style, true),
                    style.newline,
                    indent
                )
            };
            (
                insert_member(
                    text,
                    (root, root_close),
                    &root_members,
                    PERMISSIONS,
                    &style,
                    render,
                ),
                Created::Permissions,
            )
        }
        Some(permissions) => {
            let (inner, inner_close) = members(text, permissions.value).ok_or_else(unsafe_edit)?;
            match inner.iter().find(|m| m.key == DENY) {
                None => (
                    insert_member(
                        text,
                        (permissions.value, inner_close),
                        &inner,
                        DENY,
                        &style,
                        |indent, multiline| render_array(&items, indent, &style, multiline),
                    ),
                    Created::Deny,
                ),
                Some(deny) => {
                    let (present, close) = members(text, deny.value).ok_or_else(unsafe_edit)?;
                    let updated = match (present.first(), present.last()) {
                        (Some(first), Some(last)) => {
                            let lead = &text[deny.value + 1..first.start];
                            let added: String = items
                                .iter()
                                .map(|item| format!(",{}{}", lead, item))
                                .collect();
                            format!("{}{}{}", &text[..last.end], added, &text[last.end..])
                        }
                        _ => format!(
                            "{}{}{}",
                            &text[..deny.value],
                            render_array(
                                &items,
                                line_indent(text, deny.value),
                                &style,
                                style.multiline
                            ),
                            &text[close + 1..]
                        ),
                    };
                    (updated, Created::Nothing)
                }
            }
        }
    };
    (serde_json::from_str::<Value>(&updated).ok().as_ref() == Some(&expected))
        .then_some((updated, created))
        .ok_or_else(unsafe_edit)
}

/// Le texte d'un fichier de réglages créé pour porter `rules`.
pub fn deny_new_file(rules: &[String]) -> Result<String, String> {
    deny_add("{}\n", rules).map(|(text, _)| text)
}

/// Ce que devient le fichier une fois une règle retirée.
#[derive(Debug, PartialEq)]
pub enum Removal {
    /// La règle n'y est pas : rien à faire.
    Absent,
    Text(String),
    /// Le fichier n'existait que pour porter des règles posées par McpHub.
    DeleteFile,
}

/// La plage à couper pour retirer le membre `index` du conteneur `(open, close)`.
pub(super) fn cut((open, close): (usize, usize), spans: &[Span], index: usize) -> (usize, usize) {
    if index > 0 {
        (spans[index - 1].end, spans[index].end)
    } else if let Some(next) = spans.get(1) {
        (spans[0].start, next.start)
    } else {
        (open + 1, close)
    }
}

/// Retire `rule` de `permissions.deny` du texte JSON `text`, sans rien changer d'autre. Quand
/// le tableau en devient vide, ce que la pose avait créé (`created`) est retiré avec lui.
pub fn deny_remove(text: &str, rule: &str, created: Created) -> Result<Removal, String> {
    let unsafe_edit = || UNSAFE_EDIT.to_string();
    let root = skip_ws(text.as_bytes(), 0);
    let (root_members, root_close) = members(text, root).ok_or_else(unsafe_edit)?;
    let Some(permissions_at) = root_members.iter().position(|m| m.key == PERMISSIONS) else {
        return Ok(Removal::Absent);
    };
    let permissions = root_members[permissions_at].value;
    let (inner, inner_close) = members(text, permissions).ok_or_else(unsafe_edit)?;
    let Some(deny_at) = inner.iter().position(|m| m.key == DENY) else {
        return Ok(Removal::Absent);
    };
    let deny = inner[deny_at].value;
    let (items, items_close) = members(text, deny).ok_or_else(unsafe_edit)?;
    // Une règle écrite deux fois à la main : une seule est la nôtre, la dernière.
    let Some(index) = items.iter().rposition(|item| {
        serde_json::from_str::<Value>(&text[item.value..item.end])
            .ok()
            .is_some_and(|value| value.as_str() == Some(rule))
    }) else {
        return Ok(Removal::Absent);
    };
    let emptied = items.len() == 1;
    let drop_deny = emptied && created >= Created::Deny;
    let drop_permissions = drop_deny && inner.len() == 1 && created >= Created::Permissions;
    if drop_permissions && root_members.len() == 1 && created == Created::File {
        return Ok(Removal::DeleteFile);
    }
    let mut expected: Value = serde_json::from_str(text).map_err(|_| unsafe_edit())?;
    let (start, end) = if drop_permissions {
        expected
            .as_object_mut()
            .ok_or_else(unsafe_edit)?
            .remove(PERMISSIONS);
        cut((root, root_close), &root_members, permissions_at)
    } else {
        let object = expected[PERMISSIONS]
            .as_object_mut()
            .ok_or_else(unsafe_edit)?;
        if drop_deny {
            object.remove(DENY);
            cut((permissions, inner_close), &inner, deny_at)
        } else {
            let list = object
                .get_mut(DENY)
                .and_then(Value::as_array_mut)
                .ok_or_else(unsafe_edit)?;
            let at = list
                .iter()
                .rposition(|value| value.as_str() == Some(rule))
                .ok_or_else(unsafe_edit)?;
            list.remove(at);
            cut((deny, items_close), &items, index)
        }
    };
    let mut updated = text.to_string();
    updated.replace_range(start..end, "");
    (serde_json::from_str::<Value>(&updated).ok().as_ref() == Some(&expected))
        .then_some(Removal::Text(updated))
        .ok_or_else(unsafe_edit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// Ajoute puis retire : le fichier revient à son texte de départ, octet pour octet.
    fn round_trip(original: &str, expected_after_add: &str, expected_created: Created) {
        let (added, created) = deny_add(original, &rules(&["mcp__Example_Server"])).unwrap();
        assert_eq!(added, expected_after_add);
        assert_eq!(created, expected_created);
        assert_eq!(
            deny_remove(&added, "mcp__Example_Server", created).unwrap(),
            Removal::Text(original.to_string())
        );
    }

    #[test]
    fn une_regle_s_ajoute_a_un_tableau_existant_sans_toucher_au_reste() {
        round_trip(
            "{\n  \"model\": \"opus\",\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls *)\"\n    ],\n    \"deny\": [\n      \"Read(./.env)\"\n    ]\n  },\n  \"env\": {\"A\": \"1\"}\n}\n",
            "{\n  \"model\": \"opus\",\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls *)\"\n    ],\n    \"deny\": [\n      \"Read(./.env)\",\n      \"mcp__Example_Server\"\n    ]\n  },\n  \"env\": {\"A\": \"1\"}\n}\n",
            Created::Nothing,
        );
        // Sur une ligne, quatre espaces ou des tabulations : la mise en page du fichier est suivie.
        round_trip(
            "{\"permissions\":{\"deny\":[\"Read(./.env)\"]},\"z\":1}",
            "{\"permissions\":{\"deny\":[\"Read(./.env)\",\"mcp__Example_Server\"]},\"z\":1}",
            Created::Nothing,
        );
        round_trip(
            "{\n\t\"permissions\": {\n\t\t\"deny\": [\n\t\t\t\"A\"\n\t\t]\n\t}\n}",
            "{\n\t\"permissions\": {\n\t\t\"deny\": [\n\t\t\t\"A\",\n\t\t\t\"mcp__Example_Server\"\n\t\t]\n\t}\n}",
            Created::Nothing,
        );
        round_trip(
            "{\r\n    \"permissions\": {\r\n        \"deny\": []\r\n    }\r\n}\r\n",
            "{\r\n    \"permissions\": {\r\n        \"deny\": [\r\n            \"mcp__Example_Server\"\r\n        ]\r\n    }\r\n}\r\n",
            Created::Nothing,
        );
    }

    #[test]
    fn ce_qui_manque_est_cree_puis_retire_avec_la_derniere_regle() {
        round_trip(
            "{\n  \"permissions\": {\n    \"allow\": [\"Bash(ls *)\"]\n  },\n  \"model\": \"opus\"\n}\n",
            "{\n  \"permissions\": {\n    \"allow\": [\"Bash(ls *)\"],\n    \"deny\": [\n      \"mcp__Example_Server\"\n    ]\n  },\n  \"model\": \"opus\"\n}\n",
            Created::Deny,
        );
        round_trip(
            "{\n  \"model\": \"opus\",\n  \"number\": 3\n}\n",
            "{\n  \"model\": \"opus\",\n  \"number\": 3,\n  \"permissions\": {\n    \"deny\": [\n      \"mcp__Example_Server\"\n    ]\n  }\n}\n",
            Created::Permissions,
        );
        round_trip(
            "{\n  \"permissions\": {}\n}\n",
            "{\n  \"permissions\": {\n    \"deny\": [\n      \"mcp__Example_Server\"\n    ]\n  }\n}\n",
            Created::Deny,
        );
        round_trip(
            "{}",
            "{\n  \"permissions\": {\n    \"deny\": [\n      \"mcp__Example_Server\"\n    ]\n  }\n}",
            Created::Permissions,
        );
        round_trip(
            "{\"model\":\"opus\"}\n",
            "{\"model\":\"opus\",\"permissions\": {\"deny\": [\"mcp__Example_Server\"]}}\n",
            Created::Permissions,
        );
    }

    #[test]
    fn le_retrait_ne_defait_que_ce_que_la_pose_avait_cree() {
        let text = "{\n  \"permissions\": {\n    \"deny\": [\n      \"A\"\n    ]\n  }\n}\n";
        // Rien n'avait été créé : le tableau vide reste.
        assert_eq!(
            deny_remove(text, "A", Created::Nothing).unwrap(),
            Removal::Text("{\n  \"permissions\": {\n    \"deny\": []\n  }\n}\n".into())
        );
        assert_eq!(
            deny_remove(text, "A", Created::Deny).unwrap(),
            Removal::Text("{\n  \"permissions\": {}\n}\n".into())
        );
        assert_eq!(
            deny_remove(text, "A", Created::Permissions).unwrap(),
            Removal::Text("{}\n".into())
        );
        assert_eq!(
            deny_remove(text, "A", Created::File).unwrap(),
            Removal::DeleteFile
        );
        // Une autre règle, une autre clé : elles restent, et ce qui les porte aussi.
        let shared =
            "{\n  \"permissions\": {\n    \"deny\": [\n      \"A\",\n      \"B\"\n    ]\n  }\n}\n";
        assert_eq!(
            deny_remove(shared, "A", Created::File).unwrap(),
            Removal::Text(
                "{\n  \"permissions\": {\n    \"deny\": [\n      \"B\"\n    ]\n  }\n}\n".into()
            )
        );
        let with_key = "{\n  \"permissions\": {\n    \"deny\": [\n      \"A\"\n    ]\n  },\n  \"model\": \"opus\"\n}\n";
        assert_eq!(
            deny_remove(with_key, "A", Created::File).unwrap(),
            Removal::Text("{\n  \"model\": \"opus\"\n}\n".into())
        );
        assert_eq!(
            deny_remove(text, "B", Created::File).unwrap(),
            Removal::Absent
        );
        assert_eq!(
            deny_remove("{}", "A", Created::Nothing).unwrap(),
            Removal::Absent
        );
        // Écrite deux fois à la main : une seule part.
        assert_eq!(
            deny_remove(
                "{\"permissions\":{\"deny\":[\"A\",\"B\",\"A\"]}}",
                "A",
                Created::Nothing
            )
            .unwrap(),
            Removal::Text("{\"permissions\":{\"deny\":[\"A\",\"B\"]}}".into())
        );
    }

    #[test]
    fn un_fichier_cree_est_lisible_et_plusieurs_regles_s_ajoutent_d_un_coup() {
        assert_eq!(
            deny_new_file(&rules(&["A", "mcp__b"])).unwrap(),
            "{\n  \"permissions\": {\n    \"deny\": [\n      \"A\",\n      \"mcp__b\"\n    ]\n  }\n}\n"
        );
        let (added, _) = deny_add(
            "{\n  \"permissions\": {\n    \"deny\": [\n      \"A\"\n    ]\n  }\n}\n",
            &rules(&["B", "C \"quoted\""]),
        )
        .unwrap();
        assert_eq!(
            added,
            "{\n  \"permissions\": {\n    \"deny\": [\n      \"A\",\n      \"B\",\n      \"C \\\"quoted\\\"\"\n    ]\n  }\n}\n"
        );
    }

    #[test]
    fn un_texte_ambigu_n_est_pas_modifie() {
        // Deux clés `permissions` : l'analyse garde la seconde, le texte montrerait la première.
        let twice = "{\"permissions\":{\"deny\":[\"A\"]},\"permissions\":{\"deny\":[]}}";
        assert!(deny_add(twice, &rules(&["B"])).is_err());
        assert!(deny_add("[]", &rules(&["B"])).is_err());
        assert!(deny_add("{\"permissions\": 3}", &rules(&["B"])).is_err());
    }

    #[test]
    fn les_regles_sans_effet_sont_refusees() {
        assert!(check_rule("mcp__Example_Server").is_ok());
        assert!(check_rule("mcp__example__one_tool").is_ok());
        assert!(check_rule("Bash(rm *)").is_ok());
        assert!(check_rule("WebSearch").is_ok());
        assert!(check_rule("").is_err());
        assert!(check_rule("   ").is_err());
        assert!(check_rule("a\tb").is_err());
        assert!(check_rule(" WebSearch").is_err());
        assert!(check_rule("WebSearch\n").is_err());
        let refused = check_rule("mcp__example__tool(param:value)").unwrap_err();
        assert!(refused.contains("parentheses"), "{}", refused);
        assert!(check_rule("mcp__example(").is_err());
    }
}
