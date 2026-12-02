//! Les réglages imposés à Codex : ce que McpHub coupe dans `config.toml` (`~/.codex`, ou
//! `CODEX_HOME`), à partir de la section `codex` de `agents/enforced.json` :
//!
//! ```json
//! {
//!   "codex": {
//!     "disabled_servers": ["example-server"],
//!     "disabled_tools": { "example-server": ["delete_item"] },
//!     "disabled_plugins": ["example-plugin@example-market"]
//!   }
//! }
//! ```
//!
//! Trois formes, celles de la référence de configuration de Codex :
//! - un serveur MCP entier : `mcp_servers.<id>.enabled = false` ;
//! - un outil d'un serveur MCP : son nom dans `mcp_servers.<id>.disabled_tools` ;
//! - un plugin : `plugins."<nom>@<marketplace>".enabled = false`.
//!
//! Rien n'est créé pour un serveur ou un plugin que le fichier ne décrit pas : une table
//! `mcp_servers.<id>` sans `command` ni `url` est refusée par Codex (« invalid transport »)
//! et l'empêcherait de lire tout le fichier. Le réglage attend alors que la table existe.
//!
//! Comme pour Claude Code, la modification se fait sur le texte, pour que tout le reste du
//! fichier (commentaires, ordre, mise en page, fins de ligne) reste tel quel : `toml_edit`
//! ne sert qu'à analyser le fichier et à donner la position de chaque valeur. Le résultat est
//! analysé de nouveau et comparé à la même modification faite sur le document analysé, et ce
//! qui est coupé du texte ne peut être que le réglage lui-même. Au moindre écart, rien n'est
//! écrit. `sync.rs` décide de ce qui est posé ou retiré et le note au manifeste.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::ops::Range;
use std::path::Path;
use toml_edit::{Document, InlineTable, Item, Table, TableLike, Value as Toml};

pub const CONFIG_FILE: &str = "config.toml";
const MCP_SERVERS: &str = "mcp_servers";
const PLUGINS: &str = "plugins";
const ENABLED: &str = "enabled";
const DISABLED_TOOLS: &str = "disabled_tools";
const UNSAFE_EDIT: &str = "could not be edited safely: not modified";

fn unsafe_edit() -> String {
    UNSAFE_EDIT.to_string()
}

// ─── Réglages ────────────────────────────────────────────────────────────

/// Un réglage imposé à Codex.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "form", rename_all = "snake_case")]
pub enum Setting {
    /// Le serveur MCP `server` est coupé.
    Server { server: String },
    /// L'outil `tool` du serveur MCP `server` est coupé.
    Tool { server: String, tool: String },
    /// Le plugin `plugin` (`nom@marketplace`) est coupé.
    Plugin { plugin: String },
}

/// Un nom venu d'une saisie ou du fichier source : ni vide, ni bordé de blancs, sans
/// caractère de contrôle. Codex ne documente rien de plus pour un nom de serveur ou d'outil.
fn check_name(what: &str, name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err(format!("{} cannot be empty.", what));
    }
    if name != name.trim() || name.chars().any(char::is_control) {
        return Err(format!(
            "{} cannot start or end with a space, nor hold a tab or a line break.",
            what
        ));
    }
    Ok(())
}

impl Setting {
    /// Le réglage est-il acceptable ? Un plugin se nomme `nom@marketplace`, comme la clé que
    /// Codex lit.
    pub fn check(&self) -> Result<(), String> {
        match self {
            Setting::Server { server } => check_name("A server name", server),
            Setting::Tool { server, tool } => {
                check_name("A server name", server)?;
                check_name("A tool name", tool)
            }
            Setting::Plugin { plugin } => {
                check_name("A plugin name", plugin)?;
                match plugin.split_once('@') {
                    Some((name, market)) if !name.is_empty() && !market.is_empty() => Ok(()),
                    _ => Err(format!(
                        "Codex names a plugin plugin-name@marketplace-name: \"{}\" would have no effect.",
                        plugin
                    )),
                }
            }
        }
    }

    /// Le réglage tel qu'il est nommé dans un message.
    pub fn label(&self) -> String {
        match self {
            Setting::Server { server } => format!("server \"{}\"", server),
            Setting::Tool { server, tool } => format!("tool \"{}\" of server \"{}\"", tool, server),
            Setting::Plugin { plugin } => format!("plugin \"{}\"", plugin),
        }
    }

    /// La table de `config.toml` qui porte le réglage : son groupe et sa clé.
    fn table(&self) -> (&'static str, &str) {
        match self {
            Setting::Server { server } | Setting::Tool { server, .. } => (MCP_SERVERS, server),
            Setting::Plugin { plugin } => (PLUGINS, plugin),
        }
    }

    /// Ce que Codex n'a pas, quand la table du réglage manque à son fichier.
    pub fn target(&self) -> String {
        match self {
            Setting::Server { server } | Setting::Tool { server, .. } => {
                format!("MCP server \"{}\"", server)
            }
            Setting::Plugin { plugin } => format!("plugin \"{}\"", plugin),
        }
    }
}

// ─── Section `codex` du fichier source ───────────────────────────────────

const DISABLED_SERVERS: &str = "disabled_servers";
const DISABLED_PLUGINS: &str = "disabled_plugins";

fn strings(value: &Value, what: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(String::from))
                .collect::<Option<Vec<String>>>()
        })
        .ok_or_else(|| format!("{} must be a list of strings", what))
}

/// Les réglages de la section `codex` du fichier source, dans l'ordre : serveurs, outils,
/// plugins.
pub fn read_section(section: &Value) -> Result<Vec<Setting>, String> {
    let section = section.as_object().ok_or("codex must be an object")?;
    let mut settings = Vec::new();
    if let Some(servers) = section.get(DISABLED_SERVERS) {
        for server in strings(servers, "codex.disabled_servers")? {
            settings.push(Setting::Server { server });
        }
    }
    if let Some(by_server) = section.get(DISABLED_TOOLS) {
        let by_server = by_server
            .as_object()
            .ok_or("codex.disabled_tools must be an object: one list of tool names per server")?;
        for (server, tools) in by_server {
            for tool in strings(tools, &format!("codex.disabled_tools.{}", server))? {
                settings.push(Setting::Tool {
                    server: server.clone(),
                    tool,
                });
            }
        }
    }
    if let Some(plugins) = section.get(DISABLED_PLUGINS) {
        for plugin in strings(plugins, "codex.disabled_plugins")? {
            settings.push(Setting::Plugin { plugin });
        }
    }
    Ok(settings)
}

/// Ajoute (`add`) ou retire `name` de la liste `key` de `section`, retirée quand elle se vide.
fn edit_list(section: &mut Map<String, Value>, key: &str, name: &str, add: bool) {
    let slot = section.entry(key).or_insert_with(|| json!([]));
    let Some(items) = slot.as_array_mut() else {
        return;
    };
    if add {
        items.push(json!(name));
    } else {
        items.retain(|item| item.as_str() != Some(name));
    }
    if items.is_empty() {
        section.remove(key);
    }
}

/// Ajoute (`add`) ou retire `setting` de la section `codex` (déjà validée par
/// [`read_section`]).
pub fn edit_section(section: &mut Map<String, Value>, setting: &Setting, add: bool) {
    match setting {
        Setting::Server { server } => edit_list(section, DISABLED_SERVERS, server, add),
        Setting::Plugin { plugin } => edit_list(section, DISABLED_PLUGINS, plugin, add),
        Setting::Tool { server, tool } => {
            let slot = section.entry(DISABLED_TOOLS).or_insert_with(|| json!({}));
            let Some(by_server) = slot.as_object_mut() else {
                return;
            };
            edit_list(by_server, server, tool, add);
            if by_server.is_empty() {
                section.remove(DISABLED_TOOLS);
            }
        }
    }
}

// ─── Lecture de `config.toml` ────────────────────────────────────────────

/// Le texte de `config.toml` à `path`. `None` quand le fichier n'existe pas. Une erreur quand
/// il est illisible ou n'est pas du TOML : rien n'y est alors écrit.
pub fn read_config(path: &Path) -> Result<Option<String>, String> {
    let real = super::enforced::real_path(path)?;
    let bytes = match std::fs::read(&real) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} cannot be read ({})", path.display(), e)),
    };
    let wrong = |what: String| format!("{} {}: not modified", path.display(), what);
    let text = String::from_utf8(bytes).map_err(|_| wrong("is not UTF-8 text".into()))?;
    parse(&text).map_err(wrong)?;
    Ok(Some(text))
}

fn parse(text: &str) -> Result<Document<&str>, String> {
    Document::parse(text).map_err(|e| {
        let line = e
            .span()
            .map(|span| text[..span.start.min(text.len())].matches('\n').count() + 1);
        match line {
            Some(line) => format!("is not valid TOML (line {}: {})", line, e.message()),
            None => format!("is not valid TOML ({})", e.message()),
        }
    })
}

/// La table d'un serveur ou d'un plugin : une table à en-tête (`[mcp_servers.x]`), ou une
/// table en ligne (`x = { ... }`).
enum Holder<'a> {
    Table(&'a Table),
    Inline(&'a InlineTable),
}

impl Holder<'_> {
    fn like(&self) -> &dyn TableLike {
        match self {
            Holder::Table(table) => *table,
            Holder::Inline(table) => *table,
        }
    }
}

/// La table qui porte `setting`. `None` quand le fichier ne la décrit pas.
fn holder<'a>(doc: &'a Document<&str>, setting: &Setting) -> Result<Option<Holder<'a>>, String> {
    let (group, id) = setting.table();
    let Some(group_item) = doc.get(group) else {
        return Ok(None);
    };
    let tables = group_item
        .as_table_like()
        .ok_or_else(|| format!("has a \"{}\" that is not a table: not modified", group))?;
    match tables.get(id) {
        None => Ok(None),
        Some(Item::Table(table)) => Ok(Some(Holder::Table(table))),
        Some(Item::Value(Toml::InlineTable(table))) => Ok(Some(Holder::Inline(table))),
        Some(_) => Err(format!(
            "has a \"{}.{}\" that is not a table: not modified",
            group, id
        )),
    }
}

/// Les noms de `disabled_tools`. Une erreur quand ce n'est pas une liste de chaînes.
fn disabled_tools(item: &Item, server: &str) -> Result<Vec<String>, String> {
    item.as_array()
        .and_then(|tools| {
            tools
                .iter()
                .map(|tool| tool.as_str().map(String::from))
                .collect::<Option<Vec<String>>>()
        })
        .ok_or_else(|| {
            format!(
                "has a \"{}.{}.{}\" that is not a list of strings: not modified",
                MCP_SERVERS, server, DISABLED_TOOLS
            )
        })
}

/// Où en est un réglage dans le fichier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// Le fichier ne décrit pas le serveur ou le plugin : rien à couper.
    NoTarget,
    /// Le serveur, l'outil ou le plugin n'y est pas coupé.
    Off,
    /// Il y est coupé.
    On,
}

fn found_in(doc: &Document<&str>, setting: &Setting) -> Result<Found, String> {
    let Some(holder) = holder(doc, setting)? else {
        return Ok(Found::NoTarget);
    };
    let (group, id) = setting.table();
    let on = match setting {
        Setting::Server { .. } | Setting::Plugin { .. } => match holder.like().get(ENABLED) {
            None => false,
            Some(item) => !item.as_bool().ok_or_else(|| {
                format!(
                    "has a \"{}.{}.{}\" that is neither true nor false: not modified",
                    group, id, ENABLED
                )
            })?,
        },
        Setting::Tool { server, tool } => match holder.like().get(DISABLED_TOOLS) {
            None => false,
            Some(item) => disabled_tools(item, server)?.contains(tool),
        },
    };
    Ok(if on { Found::On } else { Found::Off })
}

/// Où en est `setting` dans le texte `text` de `config.toml`.
pub fn find(text: &str, setting: &Setting) -> Result<Found, String> {
    found_in(&parse(text)?, setting)
}

// ─── Modification du texte TOML ──────────────────────────────────────────

/// Ce que la pose d'un réglage a trouvé à sa place, pour le rendre au retrait.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Before {
    /// Rien : la clé `enabled` n'existait pas, ou l'outil n'était pas dans la liste. Le
    /// retrait enlève ce qui a été ajouté.
    #[default]
    Unset,
    /// `enabled = true` était écrit : le retrait le remet.
    Enabled,
    /// La liste `disabled_tools` n'existait pas : le retrait de son dernier outil l'enlève.
    NoList,
}

impl Before {
    pub fn is_unset(&self) -> bool {
        *self == Before::Unset
    }
}

/// Le document analysé, sous une forme comparable : seul le sens compte, pas la mise en page.
fn plain(item: &Item) -> Value {
    match item {
        Item::None => Value::Null,
        Item::Value(value) => plain_value(value),
        Item::Table(table) => Value::Object(
            table
                .iter()
                .map(|(key, item)| (key.to_string(), plain(item)))
                .collect(),
        ),
        Item::ArrayOfTables(tables) => Value::Array(
            tables
                .iter()
                .map(|table| {
                    Value::Object(
                        table
                            .iter()
                            .map(|(key, item)| (key.to_string(), plain(item)))
                            .collect(),
                    )
                })
                .collect(),
        ),
    }
}

fn plain_value(value: &Toml) -> Value {
    match value {
        Toml::String(text) => json!(text.value()),
        Toml::Integer(number) => json!(number.value()),
        Toml::Boolean(flag) => json!(flag.value()),
        // Un flottant et une date gardent leur type : `1.0` n'est ni `1` ni `"1.0"`.
        Toml::Float(number) => json!({"$float": number.value().to_bits()}),
        Toml::Datetime(date) => json!({"$datetime": date.value().to_string()}),
        Toml::Array(items) => Value::Array(items.iter().map(plain_value).collect()),
        Toml::InlineTable(table) => Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.to_string(), plain_value(value)))
                .collect(),
        ),
    }
}

fn plain_doc(doc: &Document<&str>) -> Value {
    plain(doc.as_item())
}

/// Le texte modifié n'est rendu que s'il s'analyse en `expected`.
fn verified(updated: String, expected: &Value) -> Result<String, String> {
    match parse(&updated) {
        Ok(doc) if plain_doc(&doc) == *expected => Ok(updated),
        _ => Err(unsafe_edit()),
    }
}

/// Une chaîne TOML entre guillemets doubles.
fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map(|pos| pos + 1).unwrap_or(0)
}

/// La fin de la ligne qui contient `at`, saut de ligne compris.
fn line_end(text: &str, at: usize) -> usize {
    text[at..]
        .find('\n')
        .map(|pos| at + pos + 1)
        .unwrap_or(text.len())
}

fn blank(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

/// La fin (exclue) d'une valeur. Une table en ligne écrite en clés à points (`a.b = 1`) n'a
/// pas de position à elle : c'est celle de sa dernière valeur.
fn value_end(value: &Toml) -> Option<usize> {
    match value {
        Toml::InlineTable(table) if table.is_dotted() => {
            table.iter().filter_map(|(_, value)| value_end(value)).max()
        }
        value => value.span().map(|span| span.end),
    }
}

fn item_end(item: &Item) -> Option<usize> {
    match item {
        Item::Value(value) => value_end(value),
        Item::Table(table) if table.is_dotted() => {
            table.iter().filter_map(|(_, item)| item_end(item)).max()
        }
        _ => None,
    }
}

/// Ajoute `assignment` (`clé = valeur`) à la table d'un serveur ou d'un plugin.
fn insert_key(text: &str, holder: &Holder, assignment: &str) -> Result<String, String> {
    match holder {
        Holder::Table(table) => {
            // Une table écrite en clés à points, ou connue seulement par ses sous-tables,
            // n'a pas de ligne d'en-tête sous laquelle écrire.
            let header = table
                .span()
                .filter(|_| !table.is_dotted() && !table.is_implicit())
                .ok_or_else(|| {
                    "describes this table without a [header] line of its own: not modified"
                        .to_string()
                })?;
            // Après la dernière clé de la table, là où on l'écrirait à la main ; sous
            // l'en-tête quand elle n'en a pas.
            let last_value = table.iter().filter_map(|(_, item)| item_end(item)).max();
            let at = line_end(text, last_value.unwrap_or(header.end).max(header.end));
            // Le retrait des clés de la table, sinon celui de son en-tête.
            let first_key = table
                .iter()
                .filter_map(|(key, _)| table.key(key)?.span())
                .map(|span| span.start)
                .filter(|start| *start >= header.end)
                .min();
            let indent_of = |at: usize| {
                let lead = &text[line_start(text, at)..at];
                blank(lead).then_some(lead)
            };
            let indent = first_key
                .and_then(indent_of)
                .or_else(|| indent_of(header.start))
                .unwrap_or("");
            // La fin de ligne de la ligne qui précède ; celle du fichier pour une dernière
            // ligne qui n'en a pas.
            let newline = if text[..at].ends_with("\r\n")
                || (!text[..at].ends_with('\n') && text.contains("\r\n"))
            {
                "\r\n"
            } else {
                "\n"
            };
            let line = if text[..at].ends_with('\n') {
                format!("{}{}{}", indent, assignment, newline)
            } else {
                format!("{}{}{}", newline, indent, assignment)
            };
            Ok(format!("{}{}{}", &text[..at], line, &text[at..]))
        }
        Holder::Inline(table) => {
            let span = table
                .span()
                .filter(|_| !table.is_dotted())
                .ok_or_else(unsafe_edit)?;
            let last = table.iter().filter_map(|(_, value)| value_end(value)).max();
            Ok(match last {
                Some(last) => format!("{}, {}{}", &text[..last], assignment, &text[last..]),
                None => format!(
                    "{}{{ {} }}{}",
                    &text[..span.start],
                    assignment,
                    &text[span.end..]
                ),
            })
        }
    }
}

/// Ajoute la chaîne `item` (déjà en TOML) à la fin du tableau `array`.
fn push_item(text: &str, array: &toml_edit::Array, item: &str) -> Result<String, String> {
    let span = array.span().ok_or_else(unsafe_edit)?;
    let spans: Vec<Range<usize>> = array
        .iter()
        .map(|value| value.span())
        .collect::<Option<_>>()
        .ok_or_else(unsafe_edit)?;
    let (Some(first), Some(last)) = (spans.first(), spans.last()) else {
        let at = span.start + 1;
        return Ok(format!("{}{}{}", &text[..at], item, &text[at..]));
    };
    // Un élément par ligne : le nouveau prend le retrait du premier.
    let lead = &text[line_start(text, first.start)..first.start];
    let separator = if text[span.start..first.start].contains('\n') && blank(lead) {
        let newline = if text[span.start..first.start].contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        format!(",{}{}", newline, lead)
    } else {
        ", ".to_string()
    };
    Ok(format!(
        "{}{}{}{}",
        &text[..last.end],
        separator,
        item,
        &text[last.end..]
    ))
}

/// Coupe `cut` du texte. Hors de `core` (le réglage lui-même), seuls des blancs et des
/// virgules peuvent partir : jamais un commentaire ni une autre valeur.
fn cut_out(text: &str, cut: Range<usize>, core: Range<usize>) -> Result<String, String> {
    let filler = |part: &str| part.chars().all(|c| c.is_whitespace() || c == ',');
    if cut.start > core.start
        || cut.end < core.end
        || !filler(&text[cut.start..core.start])
        || !filler(&text[core.end..cut.end])
    {
        return Err(unsafe_edit());
    }
    Ok(format!("{}{}", &text[..cut.start], &text[cut.end..]))
}

/// Retire le membre `index` d'une suite séparée par des virgules (éléments d'un tableau,
/// membres d'une table en ligne), dont `spans` donne les positions.
fn cut_member(text: &str, spans: &[Range<usize>], index: usize) -> Result<String, String> {
    // Des positions qui se chevauchent (clés à points entrelacées) ne se découpent pas.
    if spans.windows(2).any(|pair| pair[0].end > pair[1].start) {
        return Err(unsafe_edit());
    }
    let core = spans[index].clone();
    let only_comma = |gap: &str| gap.trim() == ",";
    if index > 0 && only_comma(&text[spans[index - 1].end..core.start]) {
        return cut_out(text, spans[index - 1].end..core.end, core);
    }
    if let Some(next) = spans.get(index + 1).filter(|_| index == 0) {
        if only_comma(&text[core.end..next.start]) {
            return cut_out(text, core.start..next.start, core);
        }
    }
    // Un commentaire sépare le membre de ses voisins : seuls le membre et sa virgule partent,
    // avec leur ligne quand ils y étaient seuls.
    let after = &text[core.end..];
    let comma = after.trim_start().starts_with(',');
    let end = if comma {
        core.end + (after.len() - after.trim_start().len()) + 1
    } else {
        core.end
    };
    let (start_of_line, end_of_line) = (line_start(text, core.start), line_end(text, end));
    if blank(&text[start_of_line..core.start]) && blank(&text[end..end_of_line]) {
        return cut_out(text, start_of_line..end_of_line, core);
    }
    cut_out(text, core.start..end, core)
}

/// Retire la clé `key` de la table d'un serveur ou d'un plugin.
fn remove_key(text: &str, holder: &Holder, key: &str) -> Result<String, String> {
    match holder {
        Holder::Table(table) => {
            if table.is_dotted() {
                return Err(unsafe_edit());
            }
            let start = table
                .key(key)
                .and_then(|key| key.span())
                .map(|span| span.start)
                .ok_or_else(unsafe_edit)?;
            let end = table.get(key).and_then(item_end).ok_or_else(unsafe_edit)?;
            let (mut from, to) = (line_start(text, start), line_end(text, end));
            if !blank(&text[from..start]) || !blank(&text[end..to]) {
                // Un commentaire suit sur la ligne : il reste.
                return cut_out(text, start..end, start..end);
            }
            // Dernière ligne d'un fichier sans saut de ligne final : c'est celui qui la
            // précède qui part, pour rendre le fichier tel qu'il était avant la pose.
            if to == text.len() && !text.ends_with('\n') && from > 0 {
                from -= if text[..from].ends_with("\r\n") { 2 } else { 1 };
            }
            cut_out(text, from..to, start..end)
        }
        Holder::Inline(table) => {
            let mut members: Vec<(bool, Range<usize>)> = Vec::new();
            for (name, value) in table.iter() {
                let start = table
                    .key(name)
                    .and_then(|key| key.span())
                    .map(|span| span.start);
                let (Some(start), Some(end)) = (start, value_end(value)) else {
                    return Err(unsafe_edit());
                };
                members.push((name == key, start..end));
            }
            members.sort_by_key(|(_, span)| span.start);
            let index = members
                .iter()
                .position(|(wanted, _)| *wanted)
                .ok_or_else(unsafe_edit)?;
            let spans: Vec<Range<usize>> = members.into_iter().map(|(_, span)| span).collect();
            cut_member(text, &spans, index)
        }
    }
}

/// La table de `setting` dans le document comparable `expected`.
fn expected_table<'a>(
    expected: &'a mut Value,
    setting: &Setting,
) -> Result<&'a mut Map<String, Value>, String> {
    let (group, id) = setting.table();
    expected
        .get_mut(group)
        .and_then(|tables| tables.get_mut(id))
        .and_then(Value::as_object_mut)
        .ok_or_else(unsafe_edit)
}

/// Pose `setting` dans le texte `text` de `config.toml`, où il n'est pas encore
/// ([`Found::Off`]), sans rien changer d'autre. Rend le nouveau texte et ce que le réglage a
/// trouvé à sa place.
pub fn apply(text: &str, setting: &Setting) -> Result<(String, Before), String> {
    let doc = parse(text)?;
    if found_in(&doc, setting)? != Found::Off {
        return Err(unsafe_edit());
    }
    let holder = holder(&doc, setting)?.ok_or_else(unsafe_edit)?;
    let mut expected = plain_doc(&doc);
    let table = expected_table(&mut expected, setting)?;
    let (updated, before) = match setting {
        Setting::Server { .. } | Setting::Plugin { .. } => {
            table.insert(ENABLED.into(), json!(false));
            match holder.like().get(ENABLED) {
                // `enabled = true` : seule la valeur change.
                Some(item) => {
                    let span = item
                        .span()
                        .filter(|span| &text[span.clone()] == "true")
                        .ok_or_else(unsafe_edit)?;
                    (
                        format!("{}false{}", &text[..span.start], &text[span.end..]),
                        Before::Enabled,
                    )
                }
                None => (
                    insert_key(text, &holder, &format!("{} = false", ENABLED))?,
                    Before::Unset,
                ),
            }
        }
        Setting::Tool { tool, .. } => {
            let item = toml_string(tool);
            let list = table
                .entry(DISABLED_TOOLS)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(unsafe_edit)?;
            list.push(json!(tool));
            match holder.like().get(DISABLED_TOOLS) {
                Some(present) => {
                    let array = present.as_array().ok_or_else(unsafe_edit)?;
                    (push_item(text, array, &item)?, Before::Unset)
                }
                None => (
                    insert_key(text, &holder, &format!("{} = [{}]", DISABLED_TOOLS, item))?,
                    Before::NoList,
                ),
            }
        }
    };
    Ok((verified(updated, &expected)?, before))
}

/// Défait la pose de `setting` dans le texte `text` de `config.toml`, sans rien changer
/// d'autre : `before` dit ce qu'il y avait à sa place. `None` quand le réglage n'y est plus
/// (retiré ou rétabli à la main) : rien à faire.
pub fn restore(text: &str, setting: &Setting, before: Before) -> Result<Option<String>, String> {
    let doc = parse(text)?;
    if found_in(&doc, setting)? != Found::On {
        return Ok(None);
    }
    let holder = holder(&doc, setting)?.ok_or_else(unsafe_edit)?;
    let mut expected = plain_doc(&doc);
    let table = expected_table(&mut expected, setting)?;
    let updated = match setting {
        Setting::Server { .. } | Setting::Plugin { .. } if before == Before::Enabled => {
            table.insert(ENABLED.into(), json!(true));
            let span = holder
                .like()
                .get(ENABLED)
                .and_then(|item| item.span())
                .filter(|span| &text[span.clone()] == "false")
                .ok_or_else(unsafe_edit)?;
            format!("{}true{}", &text[..span.start], &text[span.end..])
        }
        Setting::Server { .. } | Setting::Plugin { .. } => {
            table.remove(ENABLED);
            remove_key(text, &holder, ENABLED)?
        }
        Setting::Tool { tool, .. } => {
            let array = holder
                .like()
                .get(DISABLED_TOOLS)
                .and_then(Item::as_array)
                .ok_or_else(unsafe_edit)?;
            // Un outil écrit deux fois à la main : un seul est le nôtre, le dernier.
            let names: Vec<Option<&str>> = array.iter().map(Toml::as_str).collect();
            let index = names
                .iter()
                .rposition(|name| *name == Some(tool.as_str()))
                .ok_or_else(unsafe_edit)?;
            let spans: Vec<Range<usize>> = array
                .iter()
                .map(|value| value.span())
                .collect::<Option<_>>()
                .ok_or_else(unsafe_edit)?;
            // La liste créée par McpHub part avec son dernier outil, sauf si un commentaire
            // y a été écrit depuis : elle reste alors, vide, avec lui.
            let bare = array.span().is_some_and(|list| {
                let filler = |part: &str| part.chars().all(|c| c.is_whitespace() || c == ',');
                filler(&text[list.start + 1..spans[index].start])
                    && filler(&text[spans[index].end..list.end - 1])
            });
            if array.len() == 1 && before == Before::NoList && bare {
                table.remove(DISABLED_TOOLS);
                remove_key(text, &holder, DISABLED_TOOLS)?
            } else {
                table
                    .get_mut(DISABLED_TOOLS)
                    .and_then(Value::as_array_mut)
                    .ok_or_else(unsafe_edit)?
                    .remove(index);
                cut_member(text, &spans, index)?
            }
        }
    };
    verified(updated, &expected).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str) -> Setting {
        Setting::Server {
            server: name.into(),
        }
    }

    fn tool(server: &str, tool: &str) -> Setting {
        Setting::Tool {
            server: server.into(),
            tool: tool.into(),
        }
    }

    fn plugin(name: &str) -> Setting {
        Setting::Plugin {
            plugin: name.into(),
        }
    }

    /// Pose puis défait : le texte attendu après la pose, ce qu'elle a trouvé, et le fichier
    /// qui revient à son texte de départ, octet pour octet.
    fn round_trip(original: &str, setting: &Setting, after: &str, expected: Before) {
        assert_eq!(find(original, setting), Ok(Found::Off), "{}", original);
        let (applied, before) = apply(original, setting).unwrap();
        assert_eq!(applied, after);
        assert_eq!(before, expected);
        assert_eq!(find(&applied, setting), Ok(Found::On));
        assert_eq!(
            restore(&applied, setting, before).unwrap().as_deref(),
            Some(original)
        );
    }

    /// Un fichier chargé : commentaires, clés entre guillemets, tables en ligne, tableaux sur
    /// plusieurs lignes, chaînes multilignes, dates, tableaux de tables.
    const BUSY: &str = r#"# Réglages de Codex
model = "example-model" # le modèle
approval_policy   =   "on-request"

[mcp_servers.example]
command = "npx" # lanceur
args = [
  "-y", # sans question
  "example-server",
]
env = { TOKEN_FILE = "~/.example", "quoted key" = 'literal \ value' }

# Un serveur distant
[mcp_servers."second server"]
url = "https://example.com/mcp"
enabled = true # coupé à la main de temps en temps
disabled_tools = ["delete_item"]

[mcp_servers.example.tools.search]
approval_mode = "approve"

[plugins."example-plugin@example-market"]
enabled = true

[notes]
text = """
[mcp_servers.fake]
enabled = true
"""
since = 2026-01-01T00:00:00Z
ratio = 1.0

[[skills.config]]
name = "first"
"#;

    #[test]
    fn un_serveur_se_coupe_sans_toucher_au_reste() {
        // Clé absente : une ligne après la dernière clé de la table.
        round_trip(
            BUSY,
            &server("example"),
            &BUSY.replace(
                "'literal \\ value' }\n",
                "'literal \\ value' }\nenabled = false\n",
            ),
            Before::Unset,
        );
        // `enabled = true` : seule la valeur change, le commentaire de la ligne reste.
        round_trip(
            BUSY,
            &server("second server"),
            &BUSY.replace(
                "enabled = true # coupé à la main",
                "enabled = false # coupé à la main",
            ),
            Before::Enabled,
        );
        // Ce qui ressemble à une table dans une chaîne multiligne n'en est pas une.
        assert_eq!(find(BUSY, &server("fake")), Ok(Found::NoTarget));
    }

    #[test]
    fn un_plugin_se_coupe_et_retrouve_son_etat() {
        round_trip(
            BUSY,
            &plugin("example-plugin@example-market"),
            &BUSY.replace(
                "[plugins.\"example-plugin@example-market\"]\nenabled = true",
                "[plugins.\"example-plugin@example-market\"]\nenabled = false",
            ),
            Before::Enabled,
        );
        round_trip(
            "[plugins.\"a@b\"]\n",
            &plugin("a@b"),
            "[plugins.\"a@b\"]\nenabled = false\n",
            Before::Unset,
        );
        // Dernière ligne sans saut de ligne final : le fichier le retrouve tel quel.
        round_trip(
            "[plugins.'a@b']",
            &plugin("a@b"),
            "[plugins.'a@b']\nenabled = false",
            Before::Unset,
        );
        round_trip(
            "model = \"m\"\n\n  [plugins.\"a@b\"] # le plugin\n  note = 1\n",
            &plugin("a@b"),
            "model = \"m\"\n\n  [plugins.\"a@b\"] # le plugin\n  note = 1\n  enabled = false\n",
            Before::Unset,
        );
    }

    #[test]
    fn un_outil_s_ajoute_a_la_liste_ou_la_cree() {
        // Liste existante sur une ligne.
        round_trip(
            BUSY,
            &tool("second server", "create_item"),
            &BUSY.replace("[\"delete_item\"]", "[\"delete_item\", \"create_item\"]"),
            Before::Unset,
        );
        // Pas de liste : une ligne de plus dans la table, retirée avec son dernier outil.
        round_trip(
            BUSY,
            &tool("example", "delete_item"),
            &BUSY.replace(
                "'literal \\ value' }\n",
                "'literal \\ value' }\ndisabled_tools = [\"delete_item\"]\n",
            ),
            Before::NoList,
        );
        // Un élément par ligne, avec ou sans virgule finale, et des commentaires.
        round_trip(
            "[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = [\n    \"one\", # gardé\n    \"two\",\n]\n",
            &tool("x", "three"),
            "[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = [\n    \"one\", # gardé\n    \"two\",\n    \"three\",\n]\n",
            Before::Unset,
        );
        round_trip(
            "[mcp_servers.x]\ndisabled_tools = [\n\t\"one\"\n]\n",
            &tool("x", "two"),
            "[mcp_servers.x]\ndisabled_tools = [\n\t\"one\",\n\t\"two\"\n]\n",
            Before::Unset,
        );
        // Liste vide : elle le redevient.
        round_trip(
            "[mcp_servers.x]\ndisabled_tools = []\n",
            &tool("x", "one"),
            "[mcp_servers.x]\ndisabled_tools = [\"one\"]\n",
            Before::Unset,
        );
        round_trip(
            "[mcp_servers.x]\ndisabled_tools = [ ] # rien\n",
            &tool("x", "a \"quoted\" \\ name"),
            "[mcp_servers.x]\ndisabled_tools = [\"a \\\"quoted\\\" \\\\ name\" ] # rien\n",
            Before::Unset,
        );
    }

    #[test]
    fn les_fins_de_ligne_crlf_sont_gardees() {
        let original = "# Codex\r\n[mcp_servers.x]\r\ncommand = \"a\"\r\ndisabled_tools = [\r\n  \"one\",\r\n]\r\n\r\n[plugins.\"a@b\"]\r\nenabled = true\r\n";
        round_trip(
            original,
            &server("x"),
            &original.replace(
                "  \"one\",\r\n]\r\n",
                "  \"one\",\r\n]\r\nenabled = false\r\n",
            ),
            Before::Unset,
        );
        round_trip(
            original,
            &tool("x", "two"),
            &original.replace("\"one\",\r\n", "\"one\",\r\n  \"two\",\r\n"),
            Before::Unset,
        );
        round_trip(
            original,
            &plugin("a@b"),
            &original.replace("enabled = true", "enabled = false"),
            Before::Enabled,
        );
        round_trip(
            "[mcp_servers.x]\r\ncommand = \"a\"",
            &server("x"),
            "[mcp_servers.x]\r\ncommand = \"a\"\r\nenabled = false",
            Before::Unset,
        );
        round_trip(
            "model = \"m\"\r\n[plugins.\"a@b\"]",
            &plugin("a@b"),
            "model = \"m\"\r\n[plugins.\"a@b\"]\r\nenabled = false",
            Before::Unset,
        );
    }

    #[test]
    fn une_table_en_ligne_est_modifiee_sur_place() {
        round_trip(
            "[mcp_servers]\nx = { command = \"a\", args = [\"b\"] } # ici\ny = { url = \"https://example.com\" }\n",
            &server("x"),
            "[mcp_servers]\nx = { command = \"a\", args = [\"b\"], enabled = false } # ici\ny = { url = \"https://example.com\" }\n",
            Before::Unset,
        );
        round_trip(
            "mcp_servers = { x = { command = \"a\", enabled = true } }\n",
            &server("x"),
            "mcp_servers = { x = { command = \"a\", enabled = false } }\n",
            Before::Enabled,
        );
        round_trip(
            "[mcp_servers]\nx = { command = \"a\" }\n",
            &tool("x", "one"),
            "[mcp_servers]\nx = { command = \"a\", disabled_tools = [\"one\"] }\n",
            Before::NoList,
        );
        round_trip(
            "[plugins]\n\"a@b\" = { enabled = true }\n",
            &plugin("a@b"),
            "[plugins]\n\"a@b\" = { enabled = false }\n",
            Before::Enabled,
        );
        // Une table en ligne vide retrouve son sens, pas forcément ses blancs.
        let (applied, before) = apply("[plugins]\n\"a@b\" = {}\n", &plugin("a@b")).unwrap();
        assert_eq!(applied, "[plugins]\n\"a@b\" = { enabled = false }\n");
        assert_eq!(
            restore(&applied, &plugin("a@b"), before)
                .unwrap()
                .as_deref(),
            Some("[plugins]\n\"a@b\" = {  }\n")
        );
    }

    #[test]
    fn le_retrait_ne_defait_que_ce_que_la_pose_avait_fait() {
        let text =
            "[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = [\"one\"]\nenabled = false\n";
        // La liste existait : vidée, elle reste.
        assert_eq!(
            restore(text, &tool("x", "one"), Before::Unset)
                .unwrap()
                .as_deref(),
            Some("[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = []\nenabled = false\n")
        );
        assert_eq!(
            restore(text, &tool("x", "one"), Before::NoList)
                .unwrap()
                .as_deref(),
            Some("[mcp_servers.x]\ncommand = \"a\"\nenabled = false\n")
        );
        assert_eq!(
            restore(text, &server("x"), Before::Unset)
                .unwrap()
                .as_deref(),
            Some("[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = [\"one\"]\n")
        );
        assert_eq!(
            restore(text, &server("x"), Before::Enabled)
                .unwrap()
                .as_deref(),
            Some("[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = [\"one\"]\nenabled = true\n")
        );
        // Un autre outil dans la liste : elle reste, même créée par McpHub.
        assert_eq!(
            restore(
                "[mcp_servers.x]\ndisabled_tools = [\"one\", \"two\"]\n",
                &tool("x", "one"),
                Before::NoList
            )
            .unwrap()
            .as_deref(),
            Some("[mcp_servers.x]\ndisabled_tools = [\"two\"]\n")
        );
        // Écrit deux fois à la main : un seul part.
        assert_eq!(
            restore(
                "[mcp_servers.x]\ndisabled_tools = [\"one\", \"two\", \"one\"]\n",
                &tool("x", "one"),
                Before::Unset
            )
            .unwrap()
            .as_deref(),
            Some("[mcp_servers.x]\ndisabled_tools = [\"one\", \"two\"]\n")
        );
        // Rétabli ou retiré à la main entre-temps : rien à défaire.
        assert_eq!(
            restore(
                "[mcp_servers.x]\nenabled = true\n",
                &server("x"),
                Before::Unset
            ),
            Ok(None)
        );
        assert_eq!(
            restore("[mcp_servers.x]\n", &server("x"), Before::Enabled),
            Ok(None)
        );
        assert_eq!(
            restore("model = \"m\"\n", &tool("x", "one"), Before::NoList),
            Ok(None)
        );
    }

    #[test]
    fn un_commentaire_voisin_n_est_jamais_emporte() {
        // Un commentaire ajouté à la main sur la ligne posée : il reste.
        assert_eq!(
            restore(
                "[mcp_servers.x]\nenabled = false # pourquoi\ncommand = \"a\"\n",
                &server("x"),
                Before::Unset
            )
            .unwrap()
            .as_deref(),
            Some("[mcp_servers.x]\n # pourquoi\ncommand = \"a\"\n")
        );
        // Un commentaire entre deux outils : seul l'outil et sa ligne partent.
        assert_eq!(
            restore(
                "[mcp_servers.x]\ndisabled_tools = [\n  \"one\", # gardé\n  \"two\",\n]\n",
                &tool("x", "two"),
                Before::Unset
            )
            .unwrap()
            .as_deref(),
            Some("[mcp_servers.x]\ndisabled_tools = [\n  \"one\", # gardé\n]\n")
        );
        assert_eq!(
            restore(
                "[mcp_servers.x]\ndisabled_tools = [\n  \"one\", # premier\n  \"two\" # second\n]\n",
                &tool("x", "one"),
                Before::Unset
            )
            .unwrap()
            .as_deref(),
            Some("[mcp_servers.x]\ndisabled_tools = [\n   # premier\n  \"two\" # second\n]\n")
        );
    }

    #[test]
    fn un_commentaire_ecrit_dans_la_liste_la_garde() {
        // La liste créée par McpHub, où un commentaire a été ajouté : seul l'outil part.
        for (text, left) in [
            (
                "[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = [\n # important\n \"one\"\n]\n",
                "[mcp_servers.x]\ncommand = \"a\"\ndisabled_tools = [\n # important\n]\n",
            ),
            (
                "[mcp_servers.x]\ndisabled_tools = [ # head\n \"one\"\n]\n",
                "[mcp_servers.x]\ndisabled_tools = [ # head\n]\n",
            ),
        ] {
            assert_eq!(
                restore(text, &tool("x", "one"), Before::NoList)
                    .unwrap()
                    .as_deref(),
                Some(left)
            );
        }
    }

    #[test]
    fn des_positions_entrelacees_sont_refusees_sans_panique() {
        let text = "[mcp_servers]\nx = { env.A = \"1\", enabled = false, env.B = \"2\" }\n";
        assert_eq!(find(text, &server("x")), Ok(Found::On));
        assert!(restore(text, &server("x"), Before::Unset).is_err());
    }

    #[test]
    fn la_ligne_ajoutee_prend_la_fin_de_ligne_de_sa_voisine() {
        // Un CRLF dans une chaîne multiligne ne fait pas du fichier un fichier CRLF.
        let text = "a = \"\"\"\r\nx\"\"\"\n[mcp_servers.x]\ncommand = \"a\"\n";
        round_trip(
            text,
            &server("x"),
            &format!("{}enabled = false\n", text),
            Before::Unset,
        );
    }

    #[test]
    fn ce_que_le_fichier_ne_decrit_pas_n_est_pas_cree() {
        for text in [
            "",
            "model = \"m\"\n",
            "[mcp_servers.other]\ncommand = \"a\"\n",
        ] {
            assert_eq!(find(text, &server("x")), Ok(Found::NoTarget));
            assert_eq!(find(text, &tool("x", "one")), Ok(Found::NoTarget));
            assert_eq!(find(text, &plugin("a@b")), Ok(Found::NoTarget));
            assert!(apply(text, &server("x")).is_err());
            assert!(apply(text, &plugin("a@b")).is_err());
        }
        // Déjà coupé : rien à poser.
        assert_eq!(
            find("[mcp_servers.x]\nenabled = false\n", &server("x")),
            Ok(Found::On)
        );
        assert!(apply("[mcp_servers.x]\nenabled = false\n", &server("x")).is_err());
    }

    #[test]
    fn un_texte_ambigu_n_est_pas_modifie() {
        // Pas du TOML, ou un type inattendu : une erreur claire, rien de rendu.
        let invalid = find("[mcp_servers.x\ncommand = 1\n", &server("x")).unwrap_err();
        assert!(invalid.contains("not valid TOML (line 1"), "{}", invalid);
        assert!(find("[mcp_servers.x]\na = 1\na = 2\n", &server("x")).is_err());
        for text in [
            "mcp_servers = 3\n",
            "[mcp_servers]\nx = \"a\"\n",
            "[mcp_servers.x]\nenabled = \"no\"\n",
        ] {
            let refused = find(text, &server("x")).unwrap_err();
            assert!(refused.contains("not modified"), "{}", refused);
        }
        for text in [
            "[mcp_servers.x]\ndisabled_tools = \"one\"\n",
            "[mcp_servers.x]\ndisabled_tools = [1]\n",
        ] {
            assert!(find(text, &tool("x", "one")).is_err(), "{}", text);
        }
        // Des clés à points, ou une table connue seulement par ses sous-tables : pas de
        // ligne d'en-tête sous laquelle écrire.
        for text in [
            "mcp_servers.x.command = \"a\"\n",
            "[mcp_servers]\nx.command = \"a\"\n",
            "[plugins.\"a@b\".mcp_servers.inner]\nenabled = true\n",
        ] {
            let setting = if text.contains("plugins") {
                plugin("a@b")
            } else {
                server("x")
            };
            assert_eq!(find(text, &setting), Ok(Found::Off), "{}", text);
            let refused = apply(text, &setting).unwrap_err();
            assert!(refused.contains("not modified"), "{}: {}", text, refused);
        }
    }

    #[test]
    fn les_noms_sans_effet_sont_refuses() {
        assert!(server("example-server").check().is_ok());
        assert!(server("second server").check().is_ok());
        assert!(tool("example", "delete_item").check().is_ok());
        assert!(plugin("example-plugin@example-market").check().is_ok());
        for refused in [
            server(""),
            server("  "),
            server(" example"),
            server("a\tb"),
            tool("example", ""),
            tool("", "delete_item"),
            tool("example", "delete\nitem"),
            plugin("example-plugin"),
            plugin("@example-market"),
            plugin("example-plugin@"),
            plugin("_default"),
        ] {
            assert!(refused.check().is_err(), "{:?}", refused);
        }
    }

    #[test]
    fn la_section_du_fichier_source_se_lit_et_se_modifie() {
        let mut section = Map::new();
        let all = [
            server("example-server"),
            tool("example-server", "delete_item"),
            tool("other", "drop"),
            plugin("example-plugin@example-market"),
        ];
        for setting in &all {
            edit_section(&mut section, setting, true);
        }
        assert_eq!(
            Value::Object(section.clone()),
            json!({
                "disabled_servers": ["example-server"],
                "disabled_tools": {"example-server": ["delete_item"], "other": ["drop"]},
                "disabled_plugins": ["example-plugin@example-market"],
            })
        );
        assert_eq!(read_section(&Value::Object(section.clone())).unwrap(), all);
        for setting in &all {
            edit_section(&mut section, setting, false);
        }
        assert!(section.is_empty());
        for wrong in [
            json!([]),
            json!({"disabled_servers": "example"}),
            json!({"disabled_servers": [1]}),
            json!({"disabled_tools": ["example"]}),
            json!({"disabled_tools": {"example": "tool"}}),
            json!({"disabled_plugins": {}}),
        ] {
            assert!(read_section(&wrong).is_err(), "{}", wrong);
        }
        // Une clé inconnue de la section est ignorée à la lecture.
        assert_eq!(read_section(&json!({"later": true})).unwrap(), []);
    }
}
