//! Garde d'aiguillage : un hook `PreToolUse` de Claude Code servi par le binaire McpHub.
//!
//! Un serveur de `config.json` déclare dans `routes` les outils de l'agent qui doivent passer
//! par lui (`wrangler deploy` dans Bash → `cf-orchestrator`, un Chrome sans session →
//! `rocketwright`). Claude Code lance `McpHub hook pre-tool-use` avant chacun de ces outils ;
//! sur une règle qui correspond, l'appel est refusé et la raison dit à l'agent quoi appeler à
//! la place. Rien ne passe par le démon : config.json et projects.json sont lus directement.
//!
//! Ce que `match` lit, selon l'outil : Bash, Monitor et PowerShell, chaque commande de la
//! ligne (découpée sur `&&`, `||`, `;`, `|`, `&` et les retours à la ligne hors guillemets, corps
//! des here-documents sautés), lue depuis son début après les préfixes `VAR=x`, `env`, `sudo`,
//! `time`, `timeout N`, `nice`, `nohup`, `command`, `exec`, `npx`, `bunx`, `pnpx`, `pnpm dlx`,
//! `pnpm exec`, `yarn dlx`, `npm exec`, `bun x` et les mots-clés `then`, `do`, `else`, `elif`,
//! `!`, `{`, `(` (le motif doit reconnaître le début de la commande : un texte entre guillemets
//! d'un `echo` ou d'un `git commit -m` n'est jamais lu comme une commande) ; le texte de
//! `bash -c`, `sh -c`, `zsh -c`, `eval`, `$(…)` et des accents graves est lu comme une ligne ;
//! `which X`, `command -v X` et `type X` ne correspondent jamais. WebFetch : l'URL. WebSearch : la
//! requête. Agent : `subagent_type`. `mcp__McpHub__mcphub_call` : `serveur/outil` ;
//! `mcphub_batch` : chaque `serveur/outil` de `calls` ; `mcphub_run` : chaque
//! `call('serveur', 'outil'` du script. Tout autre outil : son champ `url`, sinon son
//! `tool_input` en JSON compact. Sans `match`, tout appel de l'outil.
//!
//! Jamais bloquant par erreur : config illisible, JSON invalide ou tout autre incident = aucune
//! sortie, code 0, une ligne sur stderr. `MCPHUB_ROUTE_GUARD=0` coupe la garde.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::route_defaults::{ActiveRoute, Source};
use crate::routing::Route;

/// Outils de Claude Code pour lesquels le hook est lancé (les règles décident ensuite).
pub const HOOK_MATCHER: &str = "^(Bash|Monitor|PowerShell|WebFetch|WebSearch|Agent|mcp__McpHub__mcphub_call|mcp__McpHub__mcphub_batch|mcp__McpHub__mcphub_run|mcp__claude-in-chrome__.*|mcp__Claude_Browser__.*|mcp__computer-use__.*)$";
/// Délai donné au hook par Claude Code, en secondes.
const HOOK_TIMEOUT_SECS: u64 = 5;
/// Sous-commande lancée par Claude Code.
const HOOK_ARGS: &str = "hook pre-tool-use";
/// Repère en tête de chaque refus (détecté par les mesures d'aiguillage).
pub const DENY_MARKER: &str = "[McpHub route]";
/// Phrase finale de chaque refus : un serveur en erreur se signale, il ne se contourne pas.
pub const DENY_FOOTER: &str = "If that server returned an error, report the error to the user and fix it; do not work around it with another tool.";
/// Taille maximale lue sur l'entrée du hook.
const MAX_INPUT_BYTES: u64 = 4 * 1024 * 1024;

const USAGE: &str = "Usage: McpHub hook pre-tool-use | install [--global] [--settings FILE] | uninstall [--settings FILE] | status [--settings FILE]";

pub fn run_cli(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("pre-tool-use") => pre_tool_use(),
        Some(command @ ("install" | "uninstall" | "status")) => {
            let settings = match settings_arg(&args[1..]) {
                Ok(path) => path,
                Err(e) => {
                    eprintln!("{}\n{}", e, USAGE);
                    return 2;
                }
            };
            let outcome = match command {
                "install" => install(&settings),
                "uninstall" => uninstall(&settings),
                _ => status(&settings),
            };
            match outcome {
                Ok(text) => {
                    println!("{}", text);
                    0
                }
                Err(e) => {
                    eprintln!("[McpHub] {}", e);
                    1
                }
            }
        }
        _ => {
            eprintln!("{}", USAGE);
            2
        }
    }
}

/// `--settings FILE` (sinon `~/.claude/settings.json`). `--global` désigne ce même fichier, les
/// réglages utilisateur de Claude Code.
fn settings_arg(args: &[String]) -> Result<PathBuf, String> {
    let mut path = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--global" => {}
            "--settings" => {
                path = Some(PathBuf::from(
                    iter.next()
                        .ok_or("--settings attend un chemin de fichier")?,
                ))
            }
            other => return Err(format!("argument inconnu : {}", other)),
        }
    }
    match path {
        Some(p) => Ok(p),
        None => default_settings_path(),
    }
}

fn default_settings_path() -> Result<PathBuf, String> {
    dirs::home_dir()
        .map(|home| home.join(".claude").join("settings.json"))
        .ok_or_else(|| "dossier personnel introuvable".to_string())
}

// ─── Hook ────────────────────────────────────────────────────────────────

fn pre_tool_use() -> i32 {
    if std::env::var("MCPHUB_ROUTE_GUARD").as_deref() == Ok("0") {
        return 0;
    }
    let mut input = String::new();
    if let Err(e) = std::io::stdin()
        .take(MAX_INPUT_BYTES)
        .read_to_string(&mut input)
    {
        eprintln!("[McpHub][route guard] entree illisible : {}", e);
        return 0;
    }
    match decide(&input) {
        Ok(Some(reason)) => println!("{}", deny_output(&reason)),
        Ok(None) => {}
        Err(e) => eprintln!("[McpHub][route guard] {}", e),
    }
    0
}

/// Sortie de refus attendue par Claude Code.
pub fn deny_output(reason: &str) -> Value {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
}

/// La raison du refus pour l'entrée d'un hook, ou `None` si l'appel passe.
fn decide(input: &str) -> Result<Option<String>, String> {
    decide_with(
        input,
        || crate::config::read_raw(&crate::config::dedicated_config_path()),
        || crate::config::read_raw(&crate::tenant::projects_path()),
    )
}

/// `decide`, avec la lecture de config.json et de projects.json fournie (projects.json n'est
/// lu que si une règle correspond).
fn decide_with(
    input: &str,
    config: impl FnOnce() -> Result<Option<Value>, String>,
    projects: impl FnOnce() -> Result<Option<Value>, String>,
) -> Result<Option<String>, String> {
    let input: Value =
        serde_json::from_str(input).map_err(|e| format!("entree JSON invalide : {}", e))?;
    if input
        .get("hook_event_name")
        .and_then(Value::as_str)
        .is_some_and(|event| event != "PreToolUse")
    {
        return Ok(None);
    }
    let tool = input
        .get("tool_name")
        .and_then(Value::as_str)
        .ok_or("tool_name absent")?;
    let empty = Value::Object(Default::default());
    let tool_input = input.get("tool_input").unwrap_or(&empty);
    let cwd = input
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(PathBuf::from);
    let Some(config) = config()? else {
        return Ok(None);
    };
    // Règles de la config et règles par défaut des serveurs reconnus, pour cet outil seulement.
    let routes = crate::route_defaults::active_routes(&config, Some(tool))?;
    let matched = matching_routes(&routes, tool, tool_input);
    if matched.is_empty() {
        return Ok(None);
    }
    let projects = projects()?;
    let visibility = Visibility::load(cwd.as_deref(), &config, projects.as_ref())?;
    Ok(matched
        .into_iter()
        .find(|(server, _)| visibility.allows(server))
        .map(|(server, route)| deny_reason(server, route)))
}

/// Règles (déjà triées par serveur) qui refusent cet appel, dans leur ordre.
pub fn matching_routes<'a>(
    routes: &'a [ActiveRoute],
    tool: &str,
    tool_input: &Value,
) -> Vec<(&'a str, &'a Route)> {
    if !routes.iter().any(|a| a.route.applies_to(tool)) {
        return Vec::new();
    }
    let subject = Subject::of(tool, tool_input);
    routes
        .iter()
        .filter(|a| a.route.applies_to(tool))
        .filter(|a| subject.matches(&a.server, &a.route))
        .map(|a| (a.server.as_str(), &a.route))
        .collect()
}

/// Ce que l'agent lit : quoi appeler à la place, puis la consigne en cas d'erreur.
pub fn deny_reason(server: &str, route: &Route) -> String {
    let call = match &route.use_tool {
        Some(tool) => format!(
            "mcphub_call {}",
            serde_json::json!({ "server": server, "tool": tool })
        ),
        None => format!(
            "mcphub_search {} to find the tool, then mcphub_call",
            serde_json::json!({ "server": server, "query": "<what you need>" })
        ),
    };
    let mut reason = format!(
        "{} Use the McpHub server {} for this: {}.",
        DENY_MARKER, server, call
    );
    if let Some(why) = &route.why {
        reason.push(' ');
        reason.push_str(why);
    }
    reason.push(' ');
    reason.push_str(DENY_FOOTER);
    reason
}

/// Ce que `match` lit pour un appel.
#[derive(Debug, PartialEq)]
enum Subject {
    /// Commandes d'une ligne Bash, lues depuis leur début (préfixes retirés).
    Commands(BashLine),
    /// Appels de serveurs McpHub : (serveur, `serveur/outil`).
    HubCalls(Vec<(String, String)>),
    /// Un texte lu en entier (URL, requête, type d'agent, JSON).
    Text(String),
}

impl Subject {
    fn of(tool: &str, input: &Value) -> Self {
        let field = |key: &str| input.get(key).and_then(Value::as_str).map(String::from);
        match tool {
            "Bash" | "PowerShell" => Subject::Commands(
                field("command")
                    .map(|c| BashLine::read(&c))
                    .unwrap_or_default(),
            ),
            // Monitor lance une commande comme Bash, ou ouvre un WebSocket (`ws.url`).
            "Monitor" => match field("command") {
                Some(command) => Subject::Commands(BashLine::read(&command)),
                None => Subject::Text(
                    input
                        .get("ws")
                        .and_then(|ws| ws.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            },
            "WebFetch" => Subject::Text(field("url").unwrap_or_default()),
            "WebSearch" => Subject::Text(field("query").unwrap_or_default()),
            "Agent" | "Task" => Subject::Text(field("subagent_type").unwrap_or_default()),
            "mcp__McpHub__mcphub_call" => Subject::HubCalls(hub_call(input).into_iter().collect()),
            "mcp__McpHub__mcphub_batch" => Subject::HubCalls(
                input
                    .get("calls")
                    .and_then(Value::as_array)
                    .map(|calls| calls.iter().filter_map(hub_call).collect())
                    .unwrap_or_default(),
            ),
            "mcp__McpHub__mcphub_run" => {
                Subject::HubCalls(field("code").map(|c| run_calls(&c)).unwrap_or_default())
            }
            _ => Subject::Text(field("url").unwrap_or_else(|| input.to_string())),
        }
    }

    /// La règle `route` du serveur `server` vise-t-elle cet appel ? Un appel McpHub vers le
    /// serveur de la règle lui-même n'est jamais refusé.
    fn matches(&self, server: &str, route: &Route) -> bool {
        match self {
            Subject::Commands(line) => match &route.pattern {
                None => true,
                Some(pattern) => {
                    line.commands
                        .iter()
                        .any(|c| pattern.find(c).is_some_and(|m| m.start() == 0))
                        || line.assignments.iter().any(|a| pattern.is_match(a))
                }
            },
            Subject::HubCalls(calls) => {
                let own = crate::proxy::normalize_server_key(server);
                calls
                    .iter()
                    .filter(|(target, _)| crate::proxy::normalize_server_key(target) != own)
                    .any(|(_, call)| route.pattern.as_ref().is_none_or(|p| p.is_match(call)))
            }
            Subject::Text(text) => route.pattern.as_ref().is_none_or(|p| p.is_match(text)),
        }
    }
}

/// `{ server, tool }` d'un appel McpHub → (serveur, `serveur/outil`).
fn hub_call(call: &Value) -> Option<(String, String)> {
    let server = call.get("server")?.as_str()?;
    let tool = call.get("tool").and_then(Value::as_str).unwrap_or("");
    Some((server.to_string(), format!("{}/{}", server, tool)))
}

/// Appels `call('serveur', 'outil'` d'un script `mcphub_run` (au mieux : textes littéraux).
fn run_calls(code: &str) -> Vec<(String, String)> {
    let Ok(pattern) =
        regex::Regex::new(r#"\bcall\s*\(\s*['"`]([^'"`]+)['"`]\s*,\s*['"`]([^'"`]+)['"`]"#)
    else {
        return Vec::new();
    };
    pattern
        .captures_iter(code)
        .map(|c| (c[1].to_string(), format!("{}/{}", &c[1], &c[2])))
        .collect()
}

// ─── Lecture d'une ligne Bash ────────────────────────────────────────────

/// Profondeur maximale de lecture des commandes imbriquées (`bash -c`, `eval`, `$(…)`).
const MAX_NESTING: usize = 3;

/// Les commandes d'une ligne Bash, chacune lue depuis son début, préfixes retirés et chemin
/// du programme réduit à son nom (`/usr/local/bin/wrangler deploy` → `wrangler deploy`). Les
/// recherches (`which`, `command -v`, `type`) sont écartées. Le texte de `bash -c "…"`,
/// `sh -c`, `zsh -c`, `eval …`, `$(…)` et des accents graves est lu à son tour comme une ligne.
#[cfg(test)]
pub fn bash_commands(line: &str) -> Vec<String> {
    BashLine::read(line).commands
}

/// Ce qu'une ligne Bash donne à lire aux règles.
#[derive(Debug, Default, PartialEq)]
struct BashLine {
    /// Commandes, lues depuis leur début.
    commands: Vec<String>,
    /// Affectations (`NOM=valeur`) : la valeur, le mot entier, et le texte d'une commande qui
    /// n'est faite que d'affectations, lus n'importe où (`f=~/.cf-orchestrator/projects.json`).
    assignments: Vec<String>,
}

impl BashLine {
    fn read(line: &str) -> Self {
        let mut read = BashLine::default();
        read.collect(line, 0);
        read
    }

    fn collect(&mut self, line: &str, depth: usize) {
        let (segments, substitutions) = scan_line(line);
        let mut inner = substitutions;
        for segment in segments {
            if let Some(subject) = command_subject(segment, &mut inner, &mut self.assignments) {
                self.commands.push(subject);
            }
        }
        if depth < MAX_NESTING {
            for text in inner {
                self.collect(&text, depth + 1);
            }
        }
    }
}

/// Découpe sur `&&`, `||`, `;`, `|`, `&` et les retours à la ligne, hors guillemets. Le corps
/// d'un here-document (`<<EOF`, `<<'EOF'`, `<<"EOF"`, `<<-EOF`) est du texte, pas des
/// commandes : il est sauté jusqu'à sa ligne de fin.
///
/// Rend aussi le texte des substitutions `$(…)` et `` `…` `` rencontrées (hors guillemets
/// simples), lues ensuite comme des lignes.
fn scan_line(line: &str) -> (Vec<&str>, Vec<String>) {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut substitutions = Vec::new();
    let at = |i: usize| chars.get(i).map(|&(_, c)| c);
    let offset = |i: usize| chars.get(i).map_or(line.len(), |&(o, _)| o);
    let mut parts = Vec::new();
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let (mut start, mut i) = (0, 0);
    let (mut single, mut double) = (false, false);
    while let Some(c) = at(i) {
        if single {
            single = c != '\'';
        } else if c == '\\' {
            i += 1;
        } else if c == '$' && at(i + 1) == Some('(') && at(i + 2) != Some('(') {
            let close = closing_paren(&chars, i + 2);
            substitutions.push(text_between(&chars, i + 2, close));
            i = close + 1;
            continue;
        } else if c == '`' {
            let close = (i + 1..chars.len())
                .find(|&j| chars[j].1 == '`' && chars[j - 1].1 != '\\')
                .unwrap_or(chars.len());
            substitutions.push(text_between(&chars, i + 1, close));
            i = close + 1;
            continue;
        } else if double {
            double = c != '"';
        } else if c == '\'' {
            single = true;
        } else if c == '"' {
            double = true;
        } else if c == '<' && at(i + 1) == Some('<') && at(i + 2) == Some('<') {
            // `<<<` : une chaîne sur la même ligne, pas un here-document.
            i += 3;
            continue;
        } else if c == '<' && at(i + 1) == Some('<') {
            let (delimiter, strip_tabs, next) = heredoc_delimiter(&chars, i + 2);
            if let Some(delimiter) = delimiter {
                heredocs.push((delimiter, strip_tabs));
            }
            i = next;
            continue;
        } else if matches!(c, ';' | '|' | '&' | '\n') && !is_redirection(&chars, i) {
            parts.push(&line[offset(start)..offset(i)]);
            if matches!((c, at(i + 1)), ('&', Some('&')) | ('|', Some('|'))) {
                i += 1;
            }
            if c == '\n' && !heredocs.is_empty() {
                i = skip_heredoc_bodies(&chars, i + 1, std::mem::take(&mut heredocs));
                start = i;
                continue;
            }
            start = i + 1;
        }
        i += 1;
    }
    parts.push(&line[offset(start).min(line.len())..]);
    let parts = parts
        .into_iter()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    (parts, substitutions)
}

fn text_between(chars: &[(usize, char)], from: usize, to: usize) -> String {
    chars[from.min(chars.len())..to.min(chars.len())]
        .iter()
        .map(|&(_, c)| c)
        .collect()
}

/// Position de la `)` qui ferme une substitution ouverte juste avant `i` (guillemets,
/// échappements, parenthèses imbriquées et corps de here-documents pris en compte), ou la fin.
fn closing_paren(chars: &[(usize, char)], mut i: usize) -> usize {
    let at = |i: usize| chars.get(i).map(|&(_, c)| c);
    let mut depth = 1;
    let (mut single, mut double) = (false, false);
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    while let Some(c) = at(i) {
        if single {
            single = c != '\'';
        } else if c == '\\' {
            i += 1;
        } else if double {
            double = c != '"';
        } else {
            match c {
                '\'' => single = true,
                '"' => double = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                '<' if at(i + 1) == Some('<') && at(i + 2) == Some('<') => i += 2,
                '<' if at(i + 1) == Some('<') => {
                    let (delimiter, strip_tabs, next) = heredoc_delimiter(chars, i + 2);
                    if let Some(delimiter) = delimiter {
                        heredocs.push((delimiter, strip_tabs));
                    }
                    i = next;
                    continue;
                }
                '\n' if !heredocs.is_empty() => {
                    i = skip_heredoc_bodies(chars, i + 1, std::mem::take(&mut heredocs));
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }
    chars.len()
}

/// Fin d'un here-document qui commence à `i` (juste après `<<`) : son délimiteur sans
/// guillemets, s'il retire les tabulations (`<<-`), et la position après le délimiteur.
fn heredoc_delimiter(chars: &[(usize, char)], mut i: usize) -> (Option<String>, bool, usize) {
    let at = |i: usize| chars.get(i).map(|&(_, c)| c);
    let strip_tabs = at(i) == Some('-');
    if strip_tabs {
        i += 1;
    }
    while matches!(at(i), Some(' ' | '\t')) {
        i += 1;
    }
    let mut delimiter = String::new();
    let mut quote: Option<char> = None;
    while let Some(c) = at(i) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => delimiter.push(c),
            (None, '\'' | '"') => quote = Some(c),
            (None, '\\') => {
                if let Some(escaped) = at(i + 1) {
                    delimiter.push(escaped);
                    i += 1;
                }
            }
            (None, c) if c.is_whitespace() || ";|&<>()".contains(c) => break,
            (None, c) => delimiter.push(c),
        }
        i += 1;
    }
    ((!delimiter.is_empty()).then_some(delimiter), strip_tabs, i)
}

/// Saute, à partir du début de ligne `i`, les corps des here-documents en attente, chacun
/// jusqu'à la ligne qui ne contient que son délimiteur. Rend la position qui suit.
fn skip_heredoc_bodies(
    chars: &[(usize, char)],
    mut i: usize,
    heredocs: Vec<(String, bool)>,
) -> usize {
    for (delimiter, strip_tabs) in heredocs {
        while i < chars.len() {
            let end = (i..chars.len())
                .find(|&j| chars[j].1 == '\n')
                .unwrap_or(chars.len());
            let text: String = chars[i..end].iter().map(|&(_, c)| c).collect();
            let text = if strip_tabs {
                text.trim_start_matches('\t')
            } else {
                text.as_str()
            };
            i = end + 1;
            if text.trim_end() == delimiter {
                break;
            }
        }
    }
    i.min(chars.len())
}

/// `&` ou `|` d'une redirection (`2>&1`, `&>fichier`, `>|fichier`) : pas un séparateur.
fn is_redirection(chars: &[(usize, char)], i: usize) -> bool {
    let at = |i: usize| chars.get(i).map(|&(_, c)| c);
    let previous = i.checked_sub(1).and_then(at);
    matches!(at(i), Some('&' | '|')) && matches!(previous, Some('>' | '<'))
        || at(i) == Some('&') && at(i + 1) == Some('>')
}

/// Un mot d'une commande : sa fin dans le texte (octets, toujours sur une limite de
/// caractère) et sa valeur sans guillemets ni barres obliques inverses.
struct Word {
    end: usize,
    text: String,
}

/// Mots d'une commande, séparés par les blancs hors guillemets. Lu caractère par caractère :
/// jamais coupé au milieu d'un caractère de plusieurs octets.
fn words(command: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut chars = command.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut text = String::new();
        let (mut single, mut double) = (false, false);
        let mut end = start;
        while let Some(&(at, c)) = chars.peek() {
            if !single && !double && c.is_whitespace() {
                break;
            }
            chars.next();
            end = at + c.len_utf8();
            match c {
                '\'' if !double => single = !single,
                '"' if !single => double = !double,
                '\\' if !single => {
                    if let Some((at, escaped)) = chars.next() {
                        end = at + escaped.len_utf8();
                        text.push(escaped);
                    }
                }
                _ => text.push(c),
            }
        }
        out.push(Word { end, text });
    }
    out
}

/// `NOM=valeur` en tête de commande.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Préfixes qui lancent la commande qui les suit : (options qui prennent une valeur, nombre
/// d'arguments avant la commande). `None` : pas un préfixe.
fn prefix(word: &str, next: Option<&str>) -> Option<(usize, &'static [&'static str], usize)> {
    // (mots du préfixe, options à valeur, arguments avant la commande)
    Some(match (word, next) {
        // Mots-clés du shell en tête de commande.
        ("then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "(", _) => {
            (1, &[], 0)
        }
        ("sudo" | "doas", _) => (
            1,
            &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U"],
            0,
        ),
        ("env", _) => (1, &["-u", "-C", "-S", "--unset", "--chdir"], 0),
        ("time", _) => (1, &["-f", "-o"], 0),
        ("nice", _) => (1, &["-n", "--adjustment"], 0),
        ("timeout", _) => (1, &["-s", "-k", "--signal", "--kill-after"], 1),
        ("nohup" | "exec", _) => (1, &["-a"], 0),
        ("command", next) if !matches!(next, Some("-v" | "-V")) => (1, &[], 0),
        ("npx" | "bunx" | "pnpx", _) => (1, &["-p", "--package", "-c", "--call"], 0),
        ("pnpm" | "yarn", Some("dlx" | "exec")) | ("npm", Some("exec")) | ("bun", Some("x")) => {
            (2, &["-p", "--package"], 0)
        }
        _ => return None,
    })
}

/// La commande lue depuis son programme : préfixes retirés, chemin réduit au nom. `None` pour
/// une recherche (`which`, `command -v`, `type`) ou une commande vide ; les affectations vont
/// dans `assignments`. Le texte d'un
/// `bash -c`, `sh -c`, `zsh -c` ou `eval` est ajouté à `inner`, pour être lu comme une ligne.
fn command_subject(
    command: &str,
    inner: &mut Vec<String>,
    assignments: &mut Vec<String>,
) -> Option<String> {
    let command = command.trim_start_matches(['(', '{', ' ', '\t']);
    let words = words(command);
    let text = |at: usize| words.get(at).map(|w| w.text.as_str());
    let mut at = 0;
    let mut only_assignments = true;
    loop {
        let Some(word) = text(at) else {
            if only_assignments && at > 0 {
                assignments.push(command.to_string());
            }
            return None;
        };
        if is_assignment(word) {
            if let Some((_, value)) = word.split_once('=') {
                assignments.push(value.to_string());
            }
            assignments.push(word.to_string());
            at += 1;
            continue;
        }
        only_assignments = false;
        let Some((length, valued, positional)) = prefix(word, text(at + 1)) else {
            break;
        };
        at += length;
        // Options du préfixe (`npx -y`, `sudo -u root`, `nice -n 10`, `--`).
        while let Some(option) = text(at).filter(|w| w.starts_with('-') && w.len() > 1) {
            at += if valued.contains(&option) { 2 } else { 1 };
            if option == "--" {
                break;
            }
        }
        at += positional;
    }
    let program = &words[at];
    let name = program.text.rsplit('/').next().unwrap_or(&program.text);
    match name {
        "which" | "type" => return None,
        "command" => return None,
        "eval" => inner.push(
            words[at + 1..]
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        "bash" | "sh" | "zsh" | "dash" | "ksh" => {
            // `-c`, `-lc`, `-ec` : le mot qui suit est une ligne de commandes.
            let flag = words[at + 1..].iter().position(|w| {
                w.text.starts_with('-')
                    && !w.text.starts_with("--")
                    && w.text[1..].chars().all(|c| c.is_ascii_alphabetic())
                    && w.text.contains('c')
            });
            if let Some(script) = flag.and_then(|f| words.get(at + 1 + f + 1)) {
                inner.push(script.text.clone());
            }
        }
        _ => {}
    }
    Some(format!("{}{}", name, &command[program.end..]))
}

// ─── Serveurs visibles depuis le dossier ─────────────────────────────────

/// Ce que le projet du dossier de l'agent laisse voir (projects.json), avec les règles du
/// client et du démon : tenant (ses serveurs, les partagés et les globaux), `allowedServers`
/// d'un projet (`"*"` : tous), `ownedServers` (seulement depuis le dossier de leur projet).
pub struct Visibility {
    tenant: Option<(crate::tenant::Context, crate::tenant::OpenServers)>,
    /// `None` : tous les serveurs (pas de projet, ou `allowedServers: ["*"]`).
    allowed: Option<HashSet<String>>,
    /// Serveur (forme normalisée) → projet qui le possède.
    owners: HashMap<String, String>,
    project: Option<String>,
}

impl Visibility {
    pub fn load(
        cwd: Option<&Path>,
        config: &Value,
        projects: Option<&Value>,
    ) -> Result<Self, String> {
        let mut visibility = Visibility {
            tenant: None,
            allowed: None,
            owners: HashMap::new(),
            project: None,
        };
        let Some(projects) = projects else {
            return Ok(visibility);
        };
        let tenants = crate::tenant::parse_projects(projects)?;
        let list = projects
            .get("projects")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (name, project) in &list {
            for server in string_items(project.get("ownedServers")) {
                visibility
                    .owners
                    .insert(crate::proxy::normalize_server_key(&server), name.clone());
            }
        }
        let Some(cwd) = cwd else {
            return Ok(visibility);
        };
        if let Some(tenant) = tenants.for_dir(cwd) {
            let servers: BTreeMap<String, Value> = config
                .get("mcpServers")
                .or_else(|| config.get("servers"))
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let open = crate::tenant::open_servers(&servers, &tenants);
            visibility.project = Some(tenant.project.clone());
            visibility.tenant = Some((
                crate::tenant::Context::Tenant(std::sync::Arc::new(tenant.clone())),
                open,
            ));
            return Ok(visibility);
        }
        let dir = crate::tenant::dir_key(cwd);
        let chosen = list
            .iter()
            .flat_map(|(name, project)| {
                string_items(project.get("workspaces"))
                    .into_iter()
                    .map(move |w| (name, project, crate::tenant::dir_key(Path::new(&w))))
            })
            .filter(|(_, _, workspace)| dir.starts_with(workspace))
            .max_by_key(|(_, _, workspace)| workspace.components().count());
        if let Some((name, project, _)) = chosen {
            visibility.project = Some(name.clone());
            let allowed = string_items(project.get("allowedServers"));
            if !allowed.iter().any(|s| s == "*") {
                visibility.allowed = Some(
                    allowed
                        .into_iter()
                        .chain(string_items(project.get("ownedServers")))
                        .map(|s| crate::proxy::normalize_server_key(&s))
                        .collect(),
                );
            }
        }
        Ok(visibility)
    }

    pub fn allows(&self, server: &str) -> bool {
        let key = crate::proxy::normalize_server_key(server);
        if let Some(owner) = self.owners.get(&key) {
            if self.project.as_ref() != Some(owner) {
                return false;
            }
        }
        if let Some((ctx, open)) = &self.tenant {
            return crate::tenant::visible(ctx, server, open, &Default::default());
        }
        self.allowed.as_ref().is_none_or(|set| set.contains(&key))
    }
}

fn string_items(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

// ─── Installation dans les réglages de Claude Code ───────────────────────

/// Commande du hook pour ce binaire.
fn hook_command() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("binaire introuvable : {}", e))?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let path = exe.to_string_lossy();
    let quoted = if path.contains([' ', '\'', '"', '$', '`', '\\']) {
        format!("'{}'", path.replace('\'', r"'\''"))
    } else {
        path.into_owned()
    };
    Ok(format!("{} {}", quoted, HOOK_ARGS))
}

/// Un hook posé par McpHub : sa commande lance un binaire McpHub avec `hook pre-tool-use`.
fn is_own_hook(hook: &Json) -> bool {
    hook.get("command")
        .and_then(Json::as_str)
        .and_then(|c| c.trim_end().strip_suffix(HOOK_ARGS))
        .is_some_and(|program| program.contains("McpHub"))
}

fn own_group(command: &str) -> Json {
    Json::Object(vec![
        ("matcher".into(), Json::String(HOOK_MATCHER.into())),
        (
            "hooks".into(),
            Json::Array(vec![Json::Object(vec![
                ("type".into(), Json::String("command".into())),
                ("command".into(), Json::String(command.into())),
                ("timeout".into(), Json::Number(HOOK_TIMEOUT_SECS.into())),
            ])]),
        ),
    ])
}

fn read_settings(path: &Path) -> Result<Option<Json>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} illisible : {}", path.display(), e)),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let json: Json = serde_json::from_str(&text).map_err(|e| {
        format!(
            "{} : JSON invalide ({}), rien n'est modifie",
            path.display(),
            e
        )
    })?;
    if !matches!(json, Json::Object(_)) {
        return Err(format!(
            "{} : la racine doit etre un objet JSON",
            path.display()
        ));
    }
    Ok(Some(json))
}

/// Fichier réel derrière `path` : les liens symboliques sont suivis (au plus 40), même vers un
/// fichier qui n'existe pas encore. Réglages gérés depuis un dépôt (dotfiles) : le lien reste.
fn link_target(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::read_link(&current) {
            Ok(target) if target.is_absolute() => current = target,
            Ok(target) => {
                current = current
                    .parent()
                    .map(|parent| parent.join(&target))
                    .unwrap_or(target)
            }
            Err(_) => break,
        }
    }
    current
}

/// Préfixe des copies gardées avant écriture : `settings.json.avant-mcphub-hook-`.
fn backup_prefix(file: &Path) -> String {
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".into());
    format!("{}.avant-mcphub-hook-", name)
}

/// Écrit les réglages dans le fichier réel (lien symbolique suivi, jamais remplacé), par
/// renommage. Avant, une copie du fichier actuel est gardée à côté de lui ; seule la plus
/// récente reste. Contenu identique : rien n'est écrit ni copié.
fn write_settings(path: &Path, json: &Json) -> Result<Option<PathBuf>, String> {
    let file = link_target(path);
    let text = serde_json::to_string_pretty(json).map_err(|e| e.to_string())? + "\n";
    let current = match std::fs::read(&file) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{} illisible : {}", file.display(), e)),
    };
    if current.as_deref() == Some(text.as_bytes()) {
        return Ok(None);
    }
    let dir = file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{} : {}", dir.display(), e))?;
    let backup = match current {
        Some(_) => {
            let prefix = backup_prefix(&file);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let copy = dir.join(format!("{}{}", prefix, stamp));
            std::fs::copy(&file, &copy).map_err(|e| format!("{} : {}", copy.display(), e))?;
            for old in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let name = old.file_name().to_string_lossy().into_owned();
                if name.starts_with(&prefix) && old.path() != copy {
                    std::fs::remove_file(old.path())
                        .map_err(|e| format!("{} : {}", old.path().display(), e))?;
                }
            }
            Some(copy)
        }
        None => None,
    };
    let tmp = file.with_extension("json.mcphub-tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{} : {}", tmp.display(), e))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("{} : {}", file.display(), e))?;
    Ok(backup)
}

/// Retire les hooks de McpHub de `PreToolUse`, et les groupes qu'il laisse vides. Rend le nombre
/// de hooks retirés.
fn remove_own(pre: &mut Vec<Json>) -> usize {
    let mut removed = 0;
    pre.retain_mut(|group| {
        let Some(Json::Array(hooks)) = group.get_mut("hooks") else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|h| !is_own_hook(h));
        let gone = before - hooks.len();
        removed += gone;
        !(gone > 0 && hooks.is_empty())
    });
    removed
}

/// Le hook de McpHub, tel qu'il est posé dans `settings` (commande), s'il y est.
fn installed_command(settings: &Json) -> Option<String> {
    let Some(Json::Array(pre)) = settings.get("hooks").and_then(|h| h.get("PreToolUse")) else {
        return None;
    };
    pre.iter()
        .filter_map(|group| match group.get("hooks") {
            Some(Json::Array(hooks)) => Some(hooks),
            _ => None,
        })
        .flatten()
        .find(|h| is_own_hook(h))
        .and_then(|h| h.get("command").and_then(Json::as_str).map(String::from))
}

pub fn install(path: &Path) -> Result<String, String> {
    let command = hook_command()?;
    install_command(path, &command)
}

fn install_command(path: &Path, command: &str) -> Result<String, String> {
    let mut settings = read_settings(path)?.unwrap_or(Json::Object(Vec::new()));
    let wanted = own_group(command);
    let hooks = settings
        .entry("hooks", Json::Object(Vec::new()))
        .ok_or_else(|| format!("{} : la racine doit etre un objet", path.display()))?;
    if !matches!(hooks, Json::Object(_)) {
        return Err(format!("{} : \"hooks\" doit etre un objet", path.display()));
    }
    let pre = hooks
        .entry("PreToolUse", Json::Array(Vec::new()))
        .ok_or("hooks n'est pas un objet")?;
    let Json::Array(pre) = pre else {
        return Err(format!(
            "{} : \"hooks.PreToolUse\" doit etre une liste",
            path.display()
        ));
    };
    let own: Vec<&Json> = pre
        .iter()
        .filter(|group| match group.get("hooks") {
            Some(Json::Array(hooks)) => hooks.iter().any(is_own_hook),
            _ => false,
        })
        .collect();
    if own.len() == 1 && own[0] == &wanted {
        return Ok(format!(
            "Route guard already installed in {}",
            path.display()
        ));
    }
    remove_own(pre);
    pre.push(wanted);
    let backup = write_settings(path, &settings)?;
    Ok(format!(
        "Route guard installed in {}{}",
        path.display(),
        backup
            .map(|b| format!(" (backup: {})", b.display()))
            .unwrap_or_default()
    ))
}

pub fn uninstall(path: &Path) -> Result<String, String> {
    let Some(mut settings) = read_settings(path)? else {
        return Ok(format!(
            "Route guard not installed ({} absent)",
            path.display()
        ));
    };
    let Some(hooks) = settings.get_mut("hooks") else {
        return Ok(format!("Route guard not installed in {}", path.display()));
    };
    let Some(Json::Array(pre)) = hooks.get_mut("PreToolUse") else {
        return Ok(format!("Route guard not installed in {}", path.display()));
    };
    if remove_own(pre) == 0 {
        return Ok(format!("Route guard not installed in {}", path.display()));
    }
    if pre.is_empty() {
        hooks.remove("PreToolUse");
    }
    if matches!(hooks, Json::Object(members) if members.is_empty()) {
        settings.remove("hooks");
    }
    let backup = write_settings(path, &settings)?;
    Ok(format!(
        "Route guard removed from {}{}",
        path.display(),
        backup
            .map(|b| format!(" (backup: {})", b.display()))
            .unwrap_or_default()
    ))
}

/// Règles actives d'une config (serveurs activés, règles par défaut comprises), triées par
/// serveur.
fn active_routes(config: Option<&Value>) -> Result<Vec<ActiveRoute>, String> {
    match config {
        Some(config) => crate::route_defaults::active_routes(config, None),
        None => Ok(Vec::new()),
    }
}

/// (règles par défaut, règles de la config) parmi `routes`.
fn count_by_source(routes: &[ActiveRoute]) -> (usize, usize) {
    let defaults = routes
        .iter()
        .filter(|a| matches!(a.source, Source::Default(_)))
        .count();
    (defaults, routes.len() - defaults)
}

/// Claude Code est-il présent sur la machine (`~/.claude`) ?
fn claude_code_present() -> bool {
    dirs::home_dir().is_some_and(|home| home.join(".claude").is_dir())
}

/// Le hook est-il posé dans les réglages utilisateur de Claude Code ?
pub fn is_installed() -> Result<bool, String> {
    let path = default_settings_path()?;
    Ok(read_settings(&path)?
        .as_ref()
        .and_then(installed_command)
        .is_some())
}

/// Ligne à montrer quand Claude Code est là et que le hook n'y est pas posé (jamais posé sans
/// demande : il modifie les réglages de Claude Code).
pub const INSTALL_SUGGESTION: &str = "Claude Code found: run `McpHub hook install` so agents are sent to your servers (wrangler to cf-orchestrator, npm outdated to depsonar…).";

/// La suggestion d'installer le hook, si Claude Code est là et que le hook n'y est pas.
pub fn install_suggestion() -> Option<&'static str> {
    (claude_code_present() && matches!(is_installed(), Ok(false))).then_some(INSTALL_SUGGESTION)
}

/// État du hook pour le tableau de bord : Claude Code présent, hook posé, règles actives.
pub fn dashboard_status() -> Value {
    let routes = crate::config::read_raw(&crate::config::dedicated_config_path())
        .and_then(|config| active_routes(config.as_ref()));
    let (routes, error) = match routes {
        Ok(routes) => (Some(count_by_source(&routes)), None),
        Err(e) => (None, Some(e)),
    };
    let (installed, settings_error) = match is_installed() {
        Ok(installed) => (installed, None),
        Err(e) => (false, Some(e)),
    };
    serde_json::json!({
        "claudeCode": claude_code_present(),
        "installed": installed,
        "settingsError": settings_error,
        "routes": routes.map(|(defaults, declared)| serde_json::json!({
            "default": defaults,
            "config": declared,
        })),
        "routesError": error,
    })
}

/// Pose ou retire le hook dans les réglages utilisateur de Claude Code (`~/.claude/settings.json`).
pub fn set_installed(installed: bool) -> Result<String, String> {
    let path = default_settings_path()?;
    if installed {
        install(&path)
    } else {
        uninstall(&path)
    }
}

/// Au premier démarrage du démon seulement (repère `route-guard-hint` dans le dossier de
/// McpHub) : la suggestion d'installer le hook, une ligne dans le journal.
pub fn first_start_hint(hub_dir: &Path) {
    let marker = hub_dir.join("route-guard-hint");
    if marker.exists() {
        return;
    }
    if let Some(line) = install_suggestion() {
        eprintln!("[McpHub] {}", line);
    }
    if let Err(e) = std::fs::write(&marker, "") {
        eprintln!("[McpHub][route guard] {} : {}", marker.display(), e);
    }
}

pub fn status(path: &Path) -> Result<String, String> {
    let installed = read_settings(path)?.as_ref().and_then(installed_command);
    let config = crate::config::read_raw(&crate::config::dedicated_config_path())?;
    let routes = active_routes(config.as_ref())?;
    let mut out = match &installed {
        Some(command) => format!(
            "Route guard: installed in {}\n  command: {}",
            path.display(),
            command
        ),
        None => format!(
            "Route guard: not installed in {} (McpHub hook install)",
            path.display()
        ),
    };
    if std::env::var("MCPHUB_ROUTE_GUARD").as_deref() == Ok("0") {
        out.push_str("\n  disabled by MCPHUB_ROUTE_GUARD=0");
    }
    if config
        .as_ref()
        .map(crate::route_defaults::defaults_enabled)
        .transpose()?
        == Some(false)
    {
        out.push_str("\n  default rules turned off (settings.routeGuard.defaults: false)");
    }
    let (defaults, declared) = count_by_source(&routes);
    out.push_str(&format!(
        "\nActive routes: {} ({} default, {} config)",
        routes.len(),
        defaults,
        declared
    ));
    for active in &routes {
        let route = &active.route;
        out.push_str(&format!(
            "\n  {} <- {}{}{}  [{}]",
            active.server,
            route.tool,
            route
                .pattern
                .as_ref()
                .map(|p| format!(" /{}/", p.as_str()))
                .unwrap_or_default(),
            route
                .use_tool
                .as_ref()
                .map(|t| format!(" -> {}", t))
                .unwrap_or_default(),
            match active.source {
                Source::Config => "config".to_string(),
                Source::Default(identity) => format!("default: {}", identity),
            },
        ));
    }
    Ok(out)
}

/// Contrôle de `McpHub doctor` : (statut, détail).
pub fn doctor_check() -> (&'static str, String) {
    let config = match crate::config::read_raw(&crate::config::dedicated_config_path()) {
        Ok(config) => config,
        Err(e) => return ("warn", format!("config unreadable: {}", e)),
    };
    let (defaults, declared) = match active_routes(config.as_ref()) {
        Ok(routes) => count_by_source(&routes),
        Err(e) => return ("error", format!("invalid routes: {}", e)),
    };
    let routes = defaults + declared;
    let counted = format!("{} default, {} config", defaults, declared);
    let path = match default_settings_path() {
        Ok(path) => path,
        Err(e) => return ("warn", e),
    };
    let installed = match read_settings(&path) {
        Ok(settings) => settings.as_ref().and_then(installed_command),
        Err(e) => return ("warn", e),
    };
    match (installed, routes) {
        (None, _) if !claude_code_present() => (
            "ok",
            format!("Claude Code not found; {} route(s) ({})", routes, counted),
        ),
        (None, 0) => (
            "ok",
            format!("not installed, no routes. {}", INSTALL_SUGGESTION),
        ),
        (None, n) => (
            "warn",
            format!(
                "not installed: {} route(s) inactive ({}). {}",
                n, counted, INSTALL_SUGGESTION
            ),
        ),
        (Some(command), n) => match hook_command() {
            Ok(current) if current != command => (
                "warn",
                format!(
                    "installed for another binary ({}): run McpHub hook install again",
                    command
                ),
            ),
            _ => (
                "ok",
                format!("installed, {} active route(s) ({})", n, counted),
            ),
        },
    }
}

// ─── JSON qui garde l'ordre des clés ─────────────────────────────────────

/// Valeur JSON dont les objets gardent l'ordre de leurs clés : les réglages de l'utilisateur
/// sont réécrits sans être réordonnés.
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => members.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Json> {
        match self {
            Json::Object(members) => members.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// La valeur de `key`, ajoutée en fin d'objet si elle manque. `None` si ce n'est pas un objet.
    fn entry(&mut self, key: &str, default: Json) -> Option<&mut Json> {
        let Json::Object(members) = self else {
            return None;
        };
        let index = match members.iter().position(|(k, _)| k == key) {
            Some(i) => i,
            None => {
                members.push((key.to_string(), default));
                members.len() - 1
            }
        };
        Some(&mut members[index].1)
    }

    fn remove(&mut self, key: &str) {
        if let Json::Object(members) = self {
            members.retain(|(k, _)| k != key);
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }
}

impl serde::Serialize for Json {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self {
            Json::Null => serializer.serialize_unit(),
            Json::Bool(b) => serializer.serialize_bool(*b),
            Json::Number(n) => n.serialize(serializer),
            Json::String(s) => serializer.serialize_str(s),
            Json::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Json::Object(members) => {
                let mut map = serializer.serialize_map(Some(members.len()))?;
                for (key, value) in members {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for Json {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JsonVisitor;
        impl<'de> serde::de::Visitor<'de> for JsonVisitor {
            type Value = Json;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_unit<E>(self) -> Result<Json, E> {
                Ok(Json::Null)
            }
            fn visit_none<E>(self) -> Result<Json, E> {
                Ok(Json::Null)
            }
            fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Json, D::Error> {
                serde::Deserialize::deserialize(d)
            }
            fn visit_bool<E>(self, b: bool) -> Result<Json, E> {
                Ok(Json::Bool(b))
            }
            fn visit_i64<E>(self, n: i64) -> Result<Json, E> {
                Ok(Json::Number(n.into()))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Json, E> {
                Ok(Json::Number(n.into()))
            }
            fn visit_f64<E: serde::de::Error>(self, n: f64) -> Result<Json, E> {
                serde_json::Number::from_f64(n)
                    .map(Json::Number)
                    .ok_or_else(|| E::custom("nombre invalide"))
            }
            fn visit_str<E>(self, s: &str) -> Result<Json, E> {
                Ok(Json::String(s.to_string()))
            }
            fn visit_string<E>(self, s: String) -> Result<Json, E> {
                Ok(Json::String(s))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Json::Array(items))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
                let mut members = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, Json>()? {
                    members.push((key, value));
                }
                Ok(Json::Object(members))
            }
        }
        deserializer.deserialize_any(JsonVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn routing(config: Value) -> Vec<ActiveRoute> {
        crate::route_defaults::active_routes(&json!({ "mcpServers": config }), None)
            .expect("config valide")
    }

    fn sample() -> Vec<ActiveRoute> {
        routing(json!({
            "cf-orchestrator": { "command": "x", "routes": [
                { "tool": "Bash", "match": "wrangler\\s+(deploy|pages)", "use": "deploy", "why": "Deploys are isolated per project." },
                { "tool": "Monitor", "match": "wrangler\\s+(deploy|pages)", "use": "deploy" }
            ]},
            "depsonar": { "command": "x", "routes": [
                { "tool": "Bash", "match": "npm\\s+(outdated|audit)", "use": "depsonar_check" },
                { "tool": "PowerShell", "match": "npm\\s+(outdated|audit)" }
            ]},
            "phonesimulator": { "command": "x", "routes": [
                { "tool": "Bash", "match": "xcrun\\s+simctl" }
            ]},
            "rocketwright": { "command": "x", "routes": [
                { "tool": "mcp__claude-in-chrome__*" },
                { "tool": "WebFetch", "match": "^https?://localhost" },
                { "tool": "Agent", "match": "^web-fetch$", "use": "fl_open" },
                { "tool": "mcp__McpHub__mcphub_call", "match": "^chrome-research/", "use": "fl_open" },
                { "tool": "mcp__McpHub__mcphub_batch", "match": "^chrome-research/" },
                { "tool": "mcp__McpHub__mcphub_run", "match": "^chrome-research/" },
                { "tool": "mcp__McpHub__mcphub_call", "match": "/fl_" }
            ]},
            "search": { "command": "x", "routes": [
                { "tool": "WebSearch", "match": "(?i)pricing" }
            ]}
        }))
    }

    fn routed(tool: &str, input: Value) -> Vec<String> {
        let routing = sample();
        matching_routes(&routing, tool, &input)
            .into_iter()
            .map(|(server, _)| server.to_string())
            .collect()
    }

    fn bash(command: &str) -> Vec<String> {
        routed("Bash", json!({ "command": command }))
    }

    #[test]
    fn commandes_lues_par_segment_depuis_leur_debut() {
        assert_eq!(bash("wrangler deploy"), ["cf-orchestrator"]);
        assert_eq!(
            bash("cd site && wrangler deploy --env prod"),
            ["cf-orchestrator"]
        );
        assert_eq!(bash("npm ci; npm outdated"), ["depsonar"]);
        assert_eq!(bash("ls | xcrun simctl list"), ["phonesimulator"]);
        assert_eq!(bash("true || wrangler pages deploy"), ["cf-orchestrator"]);
        assert_eq!(bash("echo ok\nnpm audit --json"), ["depsonar"]);
        // Préfixes : variables, npx, pnpm dlx, bunx, sudo, time, env, chemin du programme.
        assert_eq!(
            bash("CLOUDFLARE_ENV=prod FOO=1 wrangler deploy"),
            ["cf-orchestrator"]
        );
        assert_eq!(bash("npx -y wrangler deploy"), ["cf-orchestrator"]);
        assert_eq!(bash("pnpm dlx wrangler deploy"), ["cf-orchestrator"]);
        assert_eq!(bash("bunx wrangler pages deploy dist"), ["cf-orchestrator"]);
        assert_eq!(
            bash("sudo -E time env A=b npx wrangler deploy"),
            ["cf-orchestrator"]
        );
        assert_eq!(
            bash("./node_modules/.bin/wrangler deploy"),
            ["cf-orchestrator"]
        );
        assert_eq!(bash("(cd site && wrangler deploy)"), ["cf-orchestrator"]);
        assert_eq!(bash("wrangler deploy 2>&1 | tail -5"), ["cf-orchestrator"]);
        assert_eq!(bash("\"wrangler\" deploy"), ["cf-orchestrator"]);
        assert_eq!(
            bash_commands("a 2>&1 | b &> log && c >| f"),
            ["a 2>&1", "b &> log", "c >| f"]
        );
    }

    #[test]
    fn jamais_dans_un_texte_entre_guillemets_ni_une_recherche() {
        assert!(bash("git commit -m \"fix: wrangler deploy; npm audit\"").is_empty());
        assert!(bash("git commit -m 'docs: wrangler deploy && xcrun simctl'").is_empty());
        assert!(bash("echo \"run wrangler deploy\"").is_empty());
        assert!(bash("grep -r 'wrangler deploy' docs").is_empty());
        assert!(bash("which wrangler").is_empty());
        assert!(bash("command -v xcrun simctl").is_empty());
        assert!(bash("type npm").is_empty());
        assert!(bash("wrangler whoami").is_empty());
        assert!(bash("pnpm install").is_empty());
    }

    #[test]
    fn affectations_lues_n_importe_ou() {
        let routing = routing(json!({
            "cf-orchestrator": { "command": "x", "routes": [
                { "tool": "Bash", "match": "\\.cf-orchestrator/projects\\.json", "use": "deploy_status" }
            ]}
        }));
        let hit =
            |line: &str| !matching_routes(&routing, "Bash", &json!({ "command": line })).is_empty();
        assert!(hit("f=~/.cf-orchestrator/projects.json; jq -r . \"$f\""));
        assert!(hit(
            "F=\"$HOME/.cf-orchestrator/projects.json\" jq . \"$F\""
        ));
        assert!(hit("export X=1; P=~/.cf-orchestrator/projects.json"));
        // Lu depuis son début dans une commande : `cat` en tête ne correspond pas.
        assert!(!hit("cat ~/.cf-orchestrator/projects.json"));
        assert!(!hit("f=~/notes.json; jq . \"$f\""));
        let line = BashLine::read("A=1 B=x/y wrangler deploy; C=z");
        assert_eq!(line.commands, ["wrangler deploy"]);
        assert_eq!(
            line.assignments,
            ["1", "A=1", "x/y", "B=x/y", "z", "C=z", "C=z"]
        );
    }

    #[test]
    fn enveloppes_et_mots_cles_du_shell() {
        for line in [
            "pnpm exec wrangler deploy",
            "pnpm dlx wrangler deploy",
            "yarn dlx wrangler deploy",
            "yarn exec wrangler deploy",
            "bun x wrangler deploy",
            "timeout 120 wrangler deploy",
            "timeout -s KILL 5m npx wrangler deploy",
            "command wrangler deploy",
            "nohup wrangler deploy &",
            "nice -n 10 wrangler deploy",
            "sudo -u deploy wrangler deploy",
            "if true; then wrangler deploy; fi",
            "for d in a b; do wrangler deploy; done",
            "if false; then :; else wrangler deploy; fi",
            "if a; then b; elif wrangler deploy; then c; fi",
            "! wrangler deploy",
            "{ wrangler deploy; }",
            "( wrangler deploy )",
            "while wrangler deploy; do sleep 1; done",
        ] {
            assert_eq!(bash(line), ["cf-orchestrator"], "{}", line);
        }
        assert!(bash("command -v wrangler").is_empty());
        assert!(bash("timeout 5 ls").is_empty());
    }

    #[test]
    fn lignes_imbriquees_lues_a_leur_tour() {
        for line in [
            "bash -c \"cd site && wrangler deploy\"",
            "sh -c 'npx wrangler deploy'",
            "zsh -lc 'wrangler deploy'",
            "/bin/bash -ec \"wrangler pages deploy dist\"",
            "eval \"wrangler deploy\"",
            "eval wrangler deploy",
            "out=$(wrangler deploy 2>&1)",
            "echo \"$(npx wrangler deploy)\"",
            "echo `wrangler deploy`",
            "x=$(echo $(wrangler deploy))",
        ] {
            assert_eq!(bash(line), ["cf-orchestrator"], "{}", line);
        }
        // Le message d'un commit passé par $(cat <<'EOF' … EOF) reste du texte, même avec une
        // apostrophe ou une parenthèse seule.
        assert!(bash(
            "git commit -m \"$(cat <<'EOF'\nfix(x): don't wrangler deploy (1\nnpm audit\nEOF\n)\""
        )
        .is_empty());
        // Entre guillemets simples, `$(…)` n'est pas exécuté.
        assert!(bash("echo '$(wrangler deploy)'").is_empty());
        // `$((…))` est un calcul.
        assert!(bash("echo $((1 + 2))").is_empty());
        assert!(bash("bash -c 'ls -la'").is_empty());
    }

    #[test]
    fn monitor_et_powershell_lus_comme_bash() {
        assert_eq!(
            routed("Monitor", json!({ "command": "cd x && wrangler deploy" })),
            ["cf-orchestrator"]
        );
        assert_eq!(
            routed(
                "PowerShell",
                json!({ "command": "npm audit; Get-ChildItem" })
            ),
            ["depsonar"]
        );
        assert!(routed("Monitor", json!({ "ws": { "url": "wss://x" } })).is_empty());
        assert!(HOOK_MATCHER.contains("Monitor|PowerShell"));
    }

    #[test]
    fn corps_de_here_document_jamais_lu_comme_des_commandes() {
        assert!(bash("cat > f <<'EOF'\nwrangler deploy docs\nEOF").is_empty());
        assert!(bash("git commit -F - <<'EOF'\nnpm audit fix notes\nEOF").is_empty());
        assert!(bash("cat <<EOF > notes\nxcrun simctl list\nEOF\n").is_empty());
        assert!(bash("cat <<\"END\"\nnpm outdated\nEND").is_empty());
        assert!(bash("cat <<-EOF\n\twrangler deploy\n\tEOF").is_empty());
        assert!(bash("cat <<\\EOF\nwrangler deploy\nEOF").is_empty());
        // Ce qui suit la ligne de fin est de nouveau lu.
        assert_eq!(
            bash("cat > f <<'EOF'\nwrangler deploy\nEOF\nwrangler deploy"),
            ["cf-orchestrator"]
        );
        assert_eq!(
            bash("cat <<A <<B\nnpm audit\nA\nwrangler deploy\nB\nnpm audit"),
            ["depsonar"]
        );
        // `<<<` est une chaîne, pas un here-document ; la commande suivante est lue.
        assert_eq!(bash("grep x <<< \"y\"\nnpm audit"), ["depsonar"]);
        // Délimiteur jamais trouvé : tout le reste est du texte.
        assert!(bash("cat <<EOF\nwrangler deploy").is_empty());
    }

    #[test]
    fn caracteres_de_plusieurs_octets_jamais_coupes() {
        for line in [
            "echo \\é",
            "echo \\\u{1F600} && é=1 wrangler deploy",
            "\\é\\",
            "printf 'é' | ü\\ ö \"ß\" \\",
            "日本 \\語 'x\u{1F600}' \"\u{1F600}\\\u{1F600}\"",
            "\\",
            "'unterminated é",
        ] {
            let _ = bash_commands(line);
        }
        assert_eq!(bash_commands("echo \\é"), ["echo \\é"]);
        assert_eq!(bash("é=1 wrangler deploy"), Vec::<String>::new());
        assert_eq!(bash("X=é wrangler deploy"), ["cf-orchestrator"]);
    }

    #[test]
    fn sujet_selon_l_outil() {
        assert_eq!(
            routed(
                "WebFetch",
                json!({ "url": "http://localhost:5173/x", "prompt": "p" })
            ),
            ["rocketwright"]
        );
        assert!(routed("WebFetch", json!({ "url": "https://example.com" })).is_empty());
        assert_eq!(
            routed("WebSearch", json!({ "query": "Stripe PRICING" })),
            ["search"]
        );
        assert_eq!(
            routed("Agent", json!({ "subagent_type": "web-fetch" })),
            ["rocketwright"]
        );
        assert!(routed("Agent", json!({ "subagent_type": "Explore" })).is_empty());
        // Sans `match` : tout appel de l'outil.
        assert_eq!(
            routed(
                "mcp__claude-in-chrome__navigate",
                json!({ "url": "https://x" })
            ),
            ["rocketwright"]
        );
        assert!(routed(
            "mcp__Claude_Browser__navigate",
            json!({ "url": "https://x" })
        )
        .is_empty());
        // Appels McpHub : `serveur/outil`, jamais vers le serveur de la règle lui-même.
        assert_eq!(
            routed(
                "mcp__McpHub__mcphub_call",
                json!({ "server": "chrome-research", "tool": "click", "arguments": {} })
            ),
            ["rocketwright"]
        );
        assert!(routed(
            "mcp__McpHub__mcphub_call",
            json!({ "server": "rocketwright", "tool": "fl_open" })
        )
        .is_empty());
        assert_eq!(
            routed(
                "mcp__McpHub__mcphub_batch",
                json!({ "calls": [
                    { "id": "1", "server": "supabase", "tool": "execute_sql" },
                    { "id": "2", "server": "chrome-research", "tool": "navigate" }
                ]})
            ),
            ["rocketwright"]
        );
        assert_eq!(
            routed(
                "mcp__McpHub__mcphub_run",
                json!({ "code": "const p = await mcp.call(\"chrome-research\", 'screenshot', {}); return p;" })
            ),
            ["rocketwright"]
        );
        assert!(routed(
            "mcp__McpHub__mcphub_run",
            json!({ "code": "return await mcp.call('supabase', 'execute_sql', {})" })
        )
        .is_empty());
        // Outil sans règle : rien à faire.
        assert!(routed("Read", json!({ "file_path": "/x" })).is_empty());
    }

    #[test]
    fn la_raison_dit_quoi_appeler_et_finit_par_la_consigne() {
        let routing = sample();
        let (server, route) =
            matching_routes(&routing, "Bash", &json!({ "command": "wrangler deploy" }))[0];
        let reason = deny_reason(server, route);
        assert_eq!(
            reason,
            format!(
                "[McpHub route] Use the McpHub server cf-orchestrator for this: mcphub_call {{\"server\":\"cf-orchestrator\",\"tool\":\"deploy\"}}. Deploys are isolated per project. {}",
                DENY_FOOTER
            )
        );
        let without_use = Route {
            tool: "Bash".into(),
            pattern: None,
            use_tool: None,
            why: None,
        };
        let reason = deny_reason("phonesimulator", &without_use);
        assert!(
            reason.starts_with(
                "[McpHub route] Use the McpHub server phonesimulator for this: mcphub_search"
            ),
            "{}",
            reason
        );
        assert!(reason.ends_with(DENY_FOOTER));
        assert_eq!(
            deny_output("r"),
            json!({ "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "r"
            }})
        );
    }

    #[test]
    fn serveur_desactive_jamais_declenche() {
        let routing = routing(json!({
            "cf-orchestrator": { "command": "x", "disabled": true, "routes": [
                { "tool": "Bash", "match": "wrangler" }
            ]}
        }));
        assert!(
            matching_routes(&routing, "Bash", &json!({ "command": "wrangler deploy" })).is_empty()
        );
    }

    #[test]
    fn serveur_invisible_depuis_le_projet_jamais_declenche() {
        let base = std::env::temp_dir().join(format!("route-guard-vis-{}", std::process::id()));
        let (site, client, other) = (base.join("site"), base.join("client"), base.join("other"));
        for dir in [&site, &client, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let config = json!({ "mcpServers": {
            "cf-orchestrator": { "command": "x" },
            "depsonar": { "command": "x" },
            "client-db": { "command": "x" },
            "context7": { "command": "x" }
        }});
        let projects = json!({ "projects": {
            "site": {
                "workspaces": [site.to_string_lossy()],
                "allowedServers": ["depsonar"]
            },
            "client": {
                "workspaces": [client.to_string_lossy()],
                "allowedServers": ["*"],
                "ownedServers": ["client-db"]
            }
        }});
        let load = |cwd: &Path| Visibility::load(Some(cwd), &config, Some(&projects)).unwrap();
        let in_site = load(&site.join("sub"));
        assert!(in_site.allows("depsonar"));
        assert!(
            !in_site.allows("cf-orchestrator"),
            "absent d'allowedServers"
        );
        assert!(!in_site.allows("client-db"));
        let in_client = load(&client);
        assert!(
            in_client.allows("cf-orchestrator"),
            "allowedServers: [\"*\"]"
        );
        assert!(in_client.allows("client-db"), "son propriétaire");
        let elsewhere = load(&other);
        assert!(elsewhere.allows("cf-orchestrator"), "hors projet : tout");
        assert!(!elsewhere.allows("client-db"), "serveur d'un autre projet");
        // Sans projects.json : tout est visible.
        assert!(Visibility::load(Some(&other), &config, None)
            .unwrap()
            .allows("client-db"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Une config où chaque serveur connu est lancé sous une forme réelle et sous un nom qui ne
    /// dit rien de lui : seule sa commande le fait reconnaître.
    fn known_servers() -> Value {
        json!({ "mcpServers": {
            "rw": { "command": "node", "args": ["/opt/tools/rocketwright/dist/cli.js"] },
            "cf": { "command": "npx", "args": ["-y", "cf-orchestrator@1.4.0"] },
            "cloud": { "url": "https://mcp.cloudflare.com/mcp" },
            "deps": { "command": "node", "args": ["/Users/me/code/depsonar/dist/index.js"] },
            "phone": { "command": "phonesimulator" },
            "db": { "command": "node", "args": ["/Users/me/.local/share/mcp-servers/supabase/node_modules/@supabase/mcp-server-supabase/dist/cli.js"] },
            "pay": { "url": "https://mcp.stripe.com/" },
            "crawl": { "command": "deepcrawl-mcp" },
            "audit-chrome": { "command": "npx", "args": ["-y", "chrome-devtools-mcp@latest", "--browserUrl", "http://127.0.0.1:9222"] },
            "pdf": { "command": "/usr/local/bin/alto-mcp" },
            "media": { "command": "node", "args": ["/Users/me/MCP/video/dist/index.js"] }
        }})
    }

    /// Le refus du hook (entrée de Claude Code complète) pour cet appel, avec cette config.
    fn hook(config: &Value, tool: &str, tool_input: Value) -> Option<String> {
        let input = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": tool_input,
            "cwd": "/tmp/project"
        });
        decide_with(&input.to_string(), || Ok(Some(config.clone())), || Ok(None))
            .expect("hook sans erreur")
    }

    #[test]
    fn regles_par_defaut_par_le_point_d_entree_du_hook() {
        let config = known_servers();
        let bash = |command: &str| json!({ "command": command });
        let must_block: Vec<(&str, Value, &str)> = vec![
            ("Bash", bash("npm outdated --json"), "deps"),
            ("Bash", bash("pnpm audit"), "deps"),
            ("Bash", bash("cd x && npm outdated"), "deps"),
            ("Bash", bash("for p in zod esbuild; do echo \"$p $(npm view $p version)\"; done"), "deps"),
            ("Bash", bash("xcrun simctl io booted screenshot /tmp/a.png"), "phone"),
            ("Bash", bash("wrangler deploy"), "cf"),
            ("Bash", bash("pnpm exec wrangler pages deploy dist"), "cf"),
            ("Bash", bash("curl http://127.0.0.1:9222/json/list"), "rw"),
            ("Bash", bash("open -a \"Google Chrome\" https://x.com"), "rw"),
            ("Bash", bash("open https://npmjs.com/login"), "rw"),
            ("Bash", bash("qpdf --empty --pages a.pdf b.pdf -- out.pdf"), "pdf"),
            ("Bash", bash("lighthouse https://svelte.dev --output json"), "audit-chrome"),
            ("Bash", bash("jq -r 'keys' ~/.cf-orchestrator/projects.json"), "cf"),
            ("Bash", bash("f=\"$HOME/.cf-orchestrator/projects.json\"; ls -la \"$f\""), "cf"),
            (
                "Bash",
                bash("python3 -c \"\nimport json, os\nwith open(os.path.expanduser('~/.cf-orchestrator/projects.json')) as f:\n    print(json.load(f))\n\""),
                "cf",
            ),
            ("Bash", bash("wrangler secret put FOO"), "cloud"),
            ("Bash", bash("curl -s https://api.cloudflare.com/client/v4/zones"), "cloud"),
            ("Bash", bash("curl -s https://registry.npmjs.org/@sveltejs/kit/latest"), "deps"),
            (
                "Bash",
                bash("curl -s \"https://www.googleapis.com/pagespeedonline/v5/runPagespeed?url=x\""),
                "audit-chrome",
            ),
            ("Bash", bash("curl -s https://api.supabase.com/v1/projects"), "db"),
            ("Bash", bash("curl https://api.stripe.com/v1/customers"), "pay"),
            ("Bash", bash("osascript -e 'tell application \"Google Chrome\" to get URL of active tab of front window'"), "rw"),
            ("WebSearch", json!({ "query": "svelte 5 runes" }), "crawl"),
            ("WebFetch", json!({ "url": "https://svelte.dev/docs", "prompt": "p" }), "crawl"),
            ("Agent", json!({ "subagent_type": "web-fetch", "prompt": "p" }), "crawl"),
            (
                "mcp__McpHub__mcphub_call",
                json!({ "server": "audit-chrome", "tool": "click", "arguments": {} }),
                "rw",
            ),
            ("mcp__claude-in-chrome__navigate", json!({ "url": "https://x.com" }), "rw"),
            ("mcp__claude-in-chrome__tabs_context_mcp", json!({}), "rw"),
            (
                "mcp__Claude_Browser__navigate",
                json!({ "url": "https://console.cloud.google.com/projectcreate" }),
                "rw",
            ),
            (
                "mcp__Claude_Browser__navigate",
                json!({ "url": "https://app.example.com/admin/users" }),
                "rw",
            ),
            (
                "mcp__computer-use__app_click",
                json!({ "app": "Google Chrome", "x": 1, "y": 2 }),
                "rw",
            ),
        ];
        for (tool, input, server) in must_block {
            let reason = hook(&config, tool, input.clone())
                .unwrap_or_else(|| panic!("non refuse : {} {}", tool, input));
            assert!(
                reason.starts_with(&format!(
                    "{} Use the McpHub server {} for this:",
                    DENY_MARKER, server
                )),
                "{} {} : {}",
                tool,
                input,
                reason
            );
            assert!(reason.ends_with(DENY_FOOTER), "{}", reason);
        }
        let must_pass: Vec<(&str, Value)> = vec![
            ("Bash", bash("open -g https://x.com")),
            ("Bash", bash("npm install zod")),
            ("Bash", bash("npm view zod")),
            ("Bash", bash("npm audit-ci")),
            ("Bash", bash("xcrun devicectl device install app")),
            ("Bash", bash("ffmpeg -i a.mov b.mp4")),
            ("Bash", bash("ffprobe demo.mp4")),
            ("Bash", bash("git push origin wip/x")),
            ("Bash", bash("wrangler dev")),
            (
                "Bash",
                bash("wrangler d1 execute db --local --command \"select 1\""),
            ),
            (
                "Bash",
                bash("git commit -m \"edit ~/.cf-orchestrator/projects.json\""),
            ),
            ("Bash", bash("echo \"npm outdated\"")),
            ("Bash", bash("cat > notes.md <<'EOF'\nwrangler deploy\nEOF")),
            ("Bash", bash("npx playwright test")),
            ("Bash", bash("node scripts/build.mjs")),
            ("Bash", bash("which qpdf")),
            // Le serveur vidéo n'a pas d'identité sûre : aucune règle par défaut.
            ("Bash", bash("yt-dlp https://youtu.be/x")),
            (
                "mcp__McpHub__mcphub_call",
                json!({ "server": "audit-chrome", "tool": "lighthouse_audit", "arguments": {} }),
            ),
            (
                "mcp__McpHub__mcphub_call",
                json!({ "server": "audit-chrome", "tool": "navigate_page", "arguments": {} }),
            ),
            (
                "mcp__Claude_Browser__navigate",
                json!({ "url": "http://localhost:5173/" }),
            ),
            (
                "mcp__Claude_Browser__navigate",
                json!({ "url": "https://svelte.dev/docs" }),
            ),
            (
                "Agent",
                json!({ "subagent_type": "general-purpose", "prompt": "p" }),
            ),
            (
                "mcp__computer-use__app_click",
                json!({ "app": "Notes", "x": 1, "y": 2 }),
            ),
        ];
        for (tool, input) in must_pass {
            assert_eq!(
                hook(&config, tool, input.clone()),
                None,
                "{} {}",
                tool,
                input
            );
        }
    }

    #[test]
    fn regles_par_defaut_selon_l_identite_et_les_reglages() {
        let curl = json!({ "command": "curl -s https://api.supabase.com/v1/projects" });
        // Une entrée nommée supabase qui lance autre chose : aucune règle de Supabase.
        let impostor = json!({ "mcpServers": {
            "supabase": { "command": "node", "args": ["/srv/other-tool/dist/index.js"] }
        }});
        assert_eq!(hook(&impostor, "Bash", curl.clone()), None);
        // Le vrai serveur sous un autre nom : refusé, et l'agent est envoyé vers ce nom.
        let real = json!({ "mcpServers": {
            "client-db": { "command": "npx", "args": ["-y", "@supabase/mcp-server-supabase@latest"] }
        }});
        let reason = hook(&real, "Bash", curl.clone()).expect("refuse");
        assert!(
            reason.contains("mcphub_call {\"server\":\"client-db\",\"tool\":\"execute_sql\"}"),
            "{}",
            reason
        );
        // `routes` déclaré, même vide : plus de règles par défaut pour cette entrée.
        let mut own = real.clone();
        own["mcpServers"]["client-db"]["routes"] = json!([]);
        assert_eq!(hook(&own, "Bash", curl.clone()), None);
        // Réglage global coupé.
        let mut off = real.clone();
        off["settings"] = json!({ "routeGuard": { "defaults": false } });
        assert_eq!(hook(&off, "Bash", curl.clone()), None);
        // Serveur désactivé.
        let mut disabled = real;
        disabled["mcpServers"]["client-db"]["disabled"] = json!(true);
        assert_eq!(hook(&disabled, "Bash", curl), None);
        // Variante sans outil connu : le refus nomme le serveur et renvoie à la recherche.
        let bindings = json!({ "mcpServers": {
            "cf-bindings": { "url": "https://bindings.mcp.cloudflare.com/mcp" }
        }});
        let reason = hook(
            &bindings,
            "Bash",
            json!({ "command": "wrangler kv key list" }),
        )
        .expect("refuse");
        assert!(
            reason.starts_with(
                "[McpHub route] Use the McpHub server cf-bindings for this: mcphub_search"
            ),
            "{}",
            reason
        );
        // Sans serveur chrome-devtools, aucune règle sur ses outils.
        let alone = json!({ "mcpServers": { "rw": { "command": "rocketwright" } } });
        assert_eq!(
            hook(
                &alone,
                "mcp__McpHub__mcphub_call",
                json!({ "server": "chrome-research", "tool": "click" })
            ),
            None
        );
    }

    #[test]
    fn statut_dit_la_provenance_de_chaque_regle() {
        let config = json!({ "mcpServers": {
            "phone": { "command": "phonesimulator" },
            "deploy": { "command": "x", "routes": [{ "tool": "Bash", "match": "^fly\\s+deploy", "use": "deploy" }] }
        }});
        let routes = active_routes(Some(&config)).unwrap();
        assert_eq!(count_by_source(&routes), (2, 1));
        assert_eq!(routes[0].server, "deploy");
        assert_eq!(routes[0].source, Source::Config);
        assert_eq!(routes[1].source, Source::Default("phonesimulator"));
    }

    fn settings_file(tag: &str, content: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("route-guard-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        if let Some(content) = content {
            std::fs::write(&path, content).unwrap();
        }
        path
    }

    const COMMAND: &str = "/opt/McpHub/McpHub hook pre-tool-use";

    #[test]
    fn installation_fusionnee_idempotente_et_desinstallation_propre() {
        let foreign = r#"{
  "model": "opus",
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "/usr/local/bin/lint-bash" }] }
    ],
    "Stop": [{ "hooks": [{ "type": "command", "command": "say done" }] }]
  },
  "permissions": { "deny": ["Bash(rm -rf *)"] }
}"#;
        let path = settings_file("merge", Some(foreign));
        let before: Value = serde_json::from_str(foreign).unwrap();
        let first = install_command(&path, COMMAND).unwrap();
        assert!(first.starts_with("Route guard installed"), "{}", first);
        let text = std::fs::read_to_string(&path).unwrap();
        // Ordre des clés de l'utilisateur gardé.
        let (model, hooks, permissions) = (
            text.find("\"model\"").unwrap(),
            text.find("\"hooks\"").unwrap(),
            text.find("\"permissions\"").unwrap(),
        );
        assert!(model < hooks && hooks < permissions, "{}", text);
        let after: Value = serde_json::from_str(&text).unwrap();
        let pre = after["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0], before["hooks"]["PreToolUse"][0]);
        assert_eq!(
            pre[1],
            json!({ "matcher": HOOK_MATCHER, "hooks": [{ "type": "command", "command": COMMAND, "timeout": 5 }] })
        );
        assert_eq!(after["hooks"]["Stop"], before["hooks"]["Stop"]);
        assert_eq!(after["permissions"], before["permissions"]);
        // Copie de l'original avant écriture.
        let backups: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains(".avant-mcphub-hook-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), foreign);

        // Idempotent : rien de réécrit, jamais de doublon.
        let again = install_command(&path, COMMAND).unwrap();
        assert!(
            again.starts_with("Route guard already installed"),
            "{}",
            again
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        // Binaire déplacé : l'entrée est remplacée, pas doublée.
        install_command(&path, "/new/McpHub hook pre-tool-use").unwrap();
        let moved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(moved["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(
            installed_command(&serde_json::from_value::<Json>(moved).unwrap()).as_deref(),
            Some("/new/McpHub hook pre-tool-use")
        );

        // Désinstallation : seuls les hooks de McpHub partent.
        let removed = uninstall(&path).unwrap();
        assert!(removed.starts_with("Route guard removed"), "{}", removed);
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after, before);
        let twice = uninstall(&path).unwrap();
        assert!(twice.starts_with("Route guard not installed"), "{}", twice);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn reglages_en_lien_symbolique_ecrits_dans_leur_cible() {
        let path = settings_file("lien", None);
        let dir = path.parent().unwrap().to_path_buf();
        let real = dir.join("dotfiles").join("claude-settings.json");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "{ \"model\": \"opus\" }").unwrap();
        std::os::unix::fs::symlink("dotfiles/claude-settings.json", &path).unwrap();
        install_command(&path, COMMAND).unwrap();
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(written["model"], "opus");
        assert_eq!(
            written["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            COMMAND
        );
        // Une seule copie, à côté du fichier réel, et la plus récente.
        let backups = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .contains(".avant-mcphub-hook-")
                })
                .count()
        };
        assert_eq!(backups(real.parent().unwrap()), 1);
        assert_eq!(backups(&dir), 0);
        install_command(&path, "/other/McpHub hook pre-tool-use").unwrap();
        uninstall(&path).unwrap();
        assert_eq!(backups(real.parent().unwrap()), 1);
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(written, json!({ "model": "opus" }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installation_dans_un_fichier_absent_puis_retrait_complet() {
        let path = settings_file("vide", None);
        install_command(&path, COMMAND).unwrap();
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            after["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            COMMAND
        );
        uninstall(&path).unwrap();
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after, json!({}));
        // Réglages illisibles : refusés, jamais écrasés.
        std::fs::write(&path, "{ not json").unwrap();
        assert!(install_command(&path, COMMAND)
            .unwrap_err()
            .contains("JSON invalide"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn un_hook_etranger_n_est_jamais_pris_pour_celui_de_mcphub() {
        let own = |command: &str| {
            is_own_hook(&Json::Object(vec![(
                "command".into(),
                Json::String(command.into()),
            )]))
        };
        assert!(own("/Users/me/.McpHub/bin/McpHub hook pre-tool-use"));
        assert!(own("'/Applications/My Tools/McpHub' hook pre-tool-use"));
        assert!(!own("/usr/local/bin/other hook pre-tool-use"));
        assert!(!own("/Users/me/.McpHub/bin/McpHub doctor"));
    }
}
