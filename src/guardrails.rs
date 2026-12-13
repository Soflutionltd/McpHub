//! Guardrails: what the route guard (`route_guard.rs`) does with the calls its rules name.
//!
//! Each rule of a server's `routes` may carry its own `mode`; without one it follows the global
//! mode, `settings.routeGuard.mode`. The automatic second pass (`route_engine.rs`) has one
//! switch, `settings.routeGuard.engine`. Nothing written means today's behaviour: every rule on
//! `auto`, the second pass on.
//!
//! - `auto`: the call is refused and the agent is sent to the rule's server;
//! - `ask`: the call waits for the user's OK (Claude Code's own permission prompt);
//! - `off`: the call goes through.
//!
//! Who may change what: making a guardrail stronger needs nothing. Making one weaker
//! (`auto` → `ask` → `off`, the second pass off) needs the owner check of the operating system
//! (`owner_check.rs`); an agent's request is refused where there is none. The dashboard and the
//! `mcphub` tools only decide whether to ask: this module computes what a change weakens and
//! writes it.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::routing::{GuardMode, Route};

/// Tools an agent calls with `mcphub_call server="mcphub"`.
pub const GUARDRAIL_TOOLS: &[&str] = &["guardrails_list", "guardrail_set"];

pub fn is_guardrail_tool(tool: &str) -> bool {
    GUARDRAIL_TOOLS.contains(&tool)
}

/// Global settings of the route guard (`settings.routeGuard`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardSettings {
    /// Mode of every rule that does not name its own.
    pub mode: GuardMode,
    /// The automatic second pass, for calls no rule names.
    pub engine: bool,
}

impl Default for GuardSettings {
    fn default() -> Self {
        Self {
            mode: GuardMode::Auto,
            engine: true,
        }
    }
}

/// `settings.routeGuard` of a config. Absent: today's behaviour.
pub fn settings(config: &Value) -> Result<GuardSettings, String> {
    let mut out = GuardSettings::default();
    let section = match config.pointer("/settings/routeGuard") {
        None | Some(Value::Null) => return Ok(out),
        Some(Value::Object(section)) => section,
        Some(_) => return Err("settings.routeGuard must be an object { mode, engine }".into()),
    };
    for (key, value) in section {
        match key.as_str() {
            "mode" => {
                out.mode = value.as_str().and_then(GuardMode::parse).ok_or(
                    "settings.routeGuard.mode must be \"auto\", \"ask\" or \"off\"".to_string(),
                )?
            }
            "engine" => {
                out.engine = value
                    .as_bool()
                    .ok_or("settings.routeGuard.engine must be true or false".to_string())?
            }
            other => {
                return Err(format!(
                    "settings.routeGuard: unknown key \"{}\" (mode, engine)",
                    other
                ))
            }
        }
    }
    Ok(out)
}

/// The mode a rule runs in.
pub fn effective(route: &Route, settings: &GuardSettings) -> GuardMode {
    route.mode.unwrap_or(settings.mode)
}

/// Stable id of a rule: its server, tool and `match`, hashed. A rule keeps its id when another
/// rule is added or removed around it.
pub fn route_id(server: &str, tool: &str, pattern: Option<&str>) -> String {
    let mut hash = Sha256::new();
    hash.update(server.as_bytes());
    hash.update(b"\n");
    hash.update(tool.as_bytes());
    hash.update(b"\n");
    hash.update(pattern.unwrap_or("").as_bytes());
    hash.finalize()
        .iter()
        .take(5)
        .map(|b| format!("{:02x}", b))
        .collect()
}

fn id_of(server: &str, route: &Route) -> String {
    route_id(
        server,
        &route.tool,
        route.pattern.as_ref().map(regex::Regex::as_str),
    )
}

// ─── Plain words ─────────────────────────────────────────────────────────

/// What a `match` names, in words, when it is simple enough: `^wrangler\s+(deploy|pages)`
/// gives `["wrangler deploy", "wrangler pages"]`. `None`: shown in the details only.
fn plain_pattern(source: &str) -> Option<Vec<String>> {
    let mut text = source
        .trim_start_matches('^')
        .trim_end_matches('$')
        .to_string();
    for (from, to) in [
        ("(?i)", ""),
        ("(?:", "("),
        ("\\s+", " "),
        ("\\s*", " "),
        ("\\s", " "),
        ("\\b", ""),
        ("\\.", "."),
        ("\\-", "-"),
        ("\\/", "/"),
        (".*", "…"),
        (".+", "…"),
    ] {
        text = text.replace(from, to);
    }
    // One group of plain alternatives, or plain alternatives with no group.
    let alternatives: Vec<String> = match (text.find('('), text.rfind(')')) {
        (Some(open), Some(close)) if open < close => {
            let (before, inner, after) =
                (&text[..open], &text[open + 1..close], &text[close + 1..]);
            inner
                .split('|')
                .map(|choice| format!("{}{}{}", before, choice, after))
                .collect()
        }
        (None, None) => text.split('|').map(String::from).collect(),
        _ => return None,
    };
    let alternatives: Vec<String> = alternatives
        .into_iter()
        .map(|a| a.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let plain = alternatives.iter().all(|a| {
        !a.is_empty()
            && !a.contains([
                '[', ']', '{', '}', '(', ')', '*', '+', '?', '\\', '|', '^', '$',
            ])
    });
    plain.then_some(alternatives)
}

fn quoted(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|i| format!("“{}”", i)).collect();
    match items.len() {
        0 => String::new(),
        1 => items[0].clone(),
        n => format!("{} or {}", items[..n - 1].join(", "), items[n - 1]),
    }
}

/// What a rule stops, in plain words (the `match` itself is shown under details).
pub fn blocks(route: &Route) -> String {
    let source = route.pattern.as_ref().map(regex::Regex::as_str);
    let words = source.and_then(plain_pattern);
    let tool = route.tool.as_str();
    let prefix = tool.trim_end_matches('*');
    // The words for every call, for a pattern too complex to put in words, and for the words
    // `{}` stands for.
    let (every, some, named): (String, String, String) = match tool {
        "Bash" | "PowerShell" | "Monitor" => (
            "Every shell command".into(),
            "Some shell commands".into(),
            "Shell commands starting with {}".into(),
        ),
        "WebFetch" => (
            "Every web page the agent fetches".into(),
            "Some web pages".into(),
            "Web pages whose address contains {}".into(),
        ),
        "WebSearch" => (
            "Every web search".into(),
            "Some web searches".into(),
            "Web searches for {}".into(),
        ),
        "Agent" | "Task" => (
            "Every subagent".into(),
            "Some subagents".into(),
            "Subagents of type {}".into(),
        ),
        _ if tool.starts_with("mcp__McpHub__") => (
            "Every McpHub call".into(),
            "Some McpHub calls".into(),
            "McpHub calls to {}".into(),
        ),
        _ if "mcp__claude-in-chrome__".starts_with(prefix)
            || prefix.starts_with("mcp__claude-in-chrome__") =>
        {
            (
                "Claude in Chrome actions".into(),
                "Some Claude in Chrome actions".into(),
                "Claude in Chrome actions on {}".into(),
            )
        }
        _ if prefix.starts_with("mcp__Claude_Browser__") => (
            "Built-in browser actions".into(),
            "Some built-in browser actions".into(),
            "Built-in browser actions on {}".into(),
        ),
        _ if prefix.starts_with("mcp__computer-use__") => (
            "Computer-use actions".into(),
            "Some computer-use actions".into(),
            "Computer-use actions on {}".into(),
        ),
        _ => (
            format!("Every call to the tool {}", tool),
            format!("Some calls to the tool {}", tool),
            format!("Calls to the tool {} matching {{}}", tool),
        ),
    };
    match (source, words) {
        (None, _) => every,
        (Some(_), Some(words)) => named.replace("{}", &quoted(&words)),
        (Some(_), None) => some,
    }
}

/// Where a rule sends the agent.
pub fn sends_to(server: &str, route: &Route) -> String {
    match &route.use_tool {
        Some(tool) => format!("{}, tool {}", server, tool),
        None => format!("{}, the tool it finds by search", server),
    }
}

// ─── View ────────────────────────────────────────────────────────────────

/// One active rule, with what it does today.
pub struct RouteView {
    pub id: String,
    pub server: String,
    pub route: Route,
    pub effective: GuardMode,
}

/// Every active rule (enabled servers), by server then in config order.
pub fn active(config: &Value, settings: &GuardSettings) -> Result<Vec<RouteView>, String> {
    let mut routing: Vec<(String, crate::routing::ServerRouting)> =
        crate::routing::parse(config)?.into_iter().collect();
    routing.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(routing
        .into_iter()
        .flat_map(|(server, r)| {
            r.routes.into_iter().map(move |route| RouteView {
                id: id_of(&server, &route),
                effective: effective(&route, settings),
                server: server.clone(),
                route,
            })
        })
        .collect())
}

/// True while anything is weaker than today's default.
pub fn weakened(settings: &GuardSettings, routes: &[RouteView]) -> bool {
    settings.mode != GuardMode::Auto
        || !settings.engine
        || routes.iter().any(|r| r.effective != GuardMode::Auto)
}

/// What the dashboard and `guardrails_list` show.
pub fn view(config: &Value) -> Result<Value, String> {
    let settings = settings(config)?;
    let routes = active(config, &settings)?;
    let mut servers: Vec<(String, Vec<Value>)> = Vec::new();
    for r in &routes {
        let row = json!({
            "id": r.id,
            "tool": r.route.tool,
            "match": r.route.pattern.as_ref().map(regex::Regex::as_str),
            "use": r.route.use_tool,
            "why": r.route.why,
            "mode": r.route.mode.map(GuardMode::as_str),
            "effective": r.effective.as_str(),
            "blocks": blocks(&r.route),
            "sendsTo": sends_to(&r.server, &r.route),
        });
        match servers.last_mut() {
            Some((server, rows)) if *server == r.server => rows.push(row),
            _ => servers.push((r.server.clone(), vec![row])),
        }
    }
    let weaker: Vec<&RouteView> = routes
        .iter()
        .filter(|r| r.effective != GuardMode::Auto)
        .collect();
    Ok(json!({
        "mode": settings.mode.as_str(),
        "engine": settings.engine,
        "weakened": weakened(&settings, &routes),
        "routesWeakened": weaker.len(),
        "routesOff": weaker.iter().filter(|r| r.effective == GuardMode::Off).count(),
        "routes": routes.len(),
        "serverNames": server_names(config),
        "servers": servers
            .into_iter()
            .map(|(server, routes)| json!({ "server": server, "routes": routes }))
            .collect::<Vec<_>>(),
    }))
}

// ─── Changes ─────────────────────────────────────────────────────────────

/// What a change aims at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The global mode.
    All,
    /// The automatic second pass.
    Engine,
    /// One rule, by id.
    Route(String),
}

/// A change asked from the dashboard or by an agent. `mode` `None`: the rule follows the
/// global mode again (rules only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub target: Target,
    pub mode: Option<GuardMode>,
}

/// `{ target: "all" | "engine" | <rule id>, mode: "auto" | "ask" | "off" | "default" }`.
pub fn parse_change(args: &Value) -> Result<Change, String> {
    let target = match args.get("target").and_then(Value::as_str).map(str::trim) {
        Some("all") => Target::All,
        Some("engine") => Target::Engine,
        Some(id) if !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit()) => {
            Target::Route(id.to_ascii_lowercase())
        }
        _ => {
            return Err(
                "target must be \"all\" (the global mode), \"engine\" (the automatic second pass) or the id of a rule from guardrails_list".into(),
            )
        }
    };
    let mode = match args.get("mode").and_then(Value::as_str).map(str::trim) {
        Some("default") if matches!(target, Target::Route(_)) => None,
        Some(text) => Some(GuardMode::parse(text).ok_or_else(|| {
            format!(
                "mode must be \"auto\", \"ask\" or \"off\"{}",
                if matches!(target, Target::Route(_)) {
                    ", or \"default\" to follow the global mode"
                } else {
                    ""
                }
            )
        })?),
        None => return Err("mode is required".into()),
    };
    if target == Target::Engine && mode == Some(GuardMode::Ask) {
        return Err("the automatic second pass is \"auto\" (on) or \"off\"".into());
    }
    Ok(Change { target, mode })
}

/// What applying a change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub changed: bool,
    /// Each thing the change makes weaker, in words.
    pub weakened: Vec<String>,
}

fn mode_words(mode: GuardMode) -> &'static str {
    match mode {
        GuardMode::Auto => "Auto (refuse and redirect)",
        GuardMode::Ask => "Ask",
        GuardMode::Off => "Allow all",
    }
}

fn servers_mut(config: &mut Value) -> Option<&mut Map<String, Value>> {
    let key = if config.get("mcpServers").is_some() {
        "mcpServers"
    } else {
        "servers"
    };
    config.get_mut(key)?.as_object_mut()
}

/// Each rule's label and mode, by id, and whether the second pass is on.
type Snapshot = (HashMap<String, (String, GuardMode)>, bool);

/// Each rule's label and mode, by id, with the switch of the second pass. `every_rule`: the
/// rules of disabled servers too, as they will run once the server is enabled again.
fn snapshot(config: &Value, every_rule: bool) -> Result<Snapshot, String> {
    let settings = settings(config)?;
    let mut all;
    let config = if every_rule {
        all = config.clone();
        for (_, entry) in servers_mut(&mut all).into_iter().flatten() {
            if let Some(entry) = entry.as_object_mut() {
                entry.remove("disabled");
            }
        }
        &all
    } else {
        config
    };
    let rules = active(config, &settings)?
        .into_iter()
        .map(|r| {
            (
                r.id.clone(),
                (format!("{}: {}", r.server, blocks(&r.route)), r.effective),
            )
        })
        .collect();
    Ok((rules, settings.engine))
}

/// What going from `before` to `after` makes weaker, in words: a rule whose mode drops, a
/// rule that stops running (its server disabled, removed or renamed), the second pass off.
fn weakened_from(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    let mut weakened = Vec::new();
    if before.1 && !after.1 {
        weakened.push("the automatic second pass: off".to_string());
    }
    let mut rules: Vec<(&String, &(String, GuardMode))> = before.0.iter().collect();
    rules.sort();
    for (id, (label, was)) in rules {
        let now = after.0.get(id).map(|(_, mode)| *mode);
        match now {
            Some(now) if now < *was => weakened.push(format!("{} → {}", label, mode_words(now))),
            None if *was != GuardMode::Off => {
                weakened.push(format!("{} → no longer checked", label))
            }
            _ => {}
        }
    }
    weakened
}

/// What a change to config.json other than a guardrail's mode (a server disabled, removed,
/// renamed or edited) makes weaker among the guardrails that run.
pub fn weakened_between(before: &Value, after: &Value) -> Result<Vec<String>, String> {
    Ok(weakened_from(
        &snapshot(before, false)?,
        &snapshot(after, false)?,
    ))
}

/// Applies `change` to `config`. Every rule with the id is changed (the same rule written
/// twice). Errors: an unknown id, or invalid routes or settings in the config.
pub fn apply(config: &mut Value, change: &Change) -> Result<Applied, String> {
    let mut rule_written = false;
    let before_settings = settings(config)?;
    let before = snapshot(config, true)?;
    match &change.target {
        Target::All | Target::Engine => {
            if !config.get("settings").is_some_and(Value::is_object) {
                config["settings"] = json!({});
            }
            let settings = &mut config["settings"];
            if !settings.get("routeGuard").is_some_and(Value::is_object) {
                settings["routeGuard"] = json!({});
            }
            let section = &mut settings["routeGuard"];
            let mode = change.mode.unwrap_or(GuardMode::Auto);
            if change.target == Target::All {
                section["mode"] = json!(mode.as_str());
            } else {
                section["engine"] = json!(mode != GuardMode::Off);
            }
        }
        Target::Route(id) => {
            let mut found = false;
            let wanted = change.mode.map(|m| json!(m.as_str()));
            for (server, entry) in servers_mut(config).into_iter().flatten() {
                let Some(rules) = entry.get_mut("routes").and_then(Value::as_array_mut) else {
                    continue;
                };
                for rule in rules.iter_mut().filter_map(Value::as_object_mut) {
                    let tool = rule.get("tool").and_then(Value::as_str).map(str::trim);
                    let pattern = rule.get("match").and_then(Value::as_str).map(str::trim);
                    if tool.is_none_or(|tool| route_id(server, tool, pattern) != *id) {
                        continue;
                    }
                    found = true;
                    if rule.get("mode") != wanted.as_ref() {
                        rule_written = true;
                    }
                    match &wanted {
                        Some(mode) => {
                            rule.insert("mode".into(), mode.clone());
                        }
                        None => {
                            rule.remove("mode");
                        }
                    }
                }
            }
            if !found {
                return Err(format!(
                    "no rule with the id {}: guardrails_list gives the ids of the active rules",
                    id
                ));
            }
        }
    }
    let after_settings = settings(config)?;
    let after = snapshot(config, true)?;
    let changed = rule_written
        || before_settings != after_settings
        || before
            .0
            .iter()
            .any(|(id, (_, mode))| after.0.get(id).map(|a| a.1) != Some(*mode));
    let weakened = weakened_from(&before, &after);
    Ok(Applied { changed, weakened })
}

/// The reason shown by the owner check ("McpHub is trying to …"): built from the change
/// itself, never from text an agent wrote.
pub fn owner_reason(weakened: &[String], by_agent: bool) -> String {
    let first = weakened.first().cloned().unwrap_or_default();
    let more = weakened.len().saturating_sub(1);
    format!(
        "weaken a guardrail{}: {}{}",
        if by_agent {
            " at an AI agent's request"
        } else {
            ""
        },
        first,
        if more > 0 {
            format!(" (and {} more)", more)
        } else {
            String::new()
        }
    )
}

/// The line written to the audit log for a change.
pub fn audit_action(change: &Change) -> String {
    let target = match &change.target {
        Target::All => "all".to_string(),
        Target::Engine => "engine".to_string(),
        Target::Route(id) => id.clone(),
    };
    format!(
        "guardrails:{}={}",
        target,
        change.mode.map(GuardMode::as_str).unwrap_or("default")
    )
}

// ─── Creating, editing and removing rules ────────────────────────────────

/// A rule written, changed or removed from the dashboard.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleEdit {
    /// A new rule on `server`.
    Create {
        server: String,
        rule: Map<String, Value>,
    },
    /// The rule `id` gets new `tool`, `match`, `use` and `why` (its mode is kept).
    Update {
        id: String,
        rule: Map<String, Value>,
    },
    /// The rule `id` is removed.
    Delete { id: String },
}

/// The fields of a rule from a request: `tool` required, `match`, `use`, `why` and (on
/// creation) `mode` optional; an empty text means "none".
fn rule_fields(body: &Value, with_mode: bool) -> Result<Map<String, Value>, String> {
    let mut rule = Map::new();
    let keys: &[&str] = if with_mode {
        &["tool", "match", "use", "why", "mode"]
    } else {
        &["tool", "match", "use", "why"]
    };
    for key in keys {
        match body.get(*key) {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) if text.trim().is_empty() => {}
            Some(Value::String(text)) => {
                rule.insert(key.to_string(), json!(text.trim()));
            }
            Some(_) => return Err(format!("{} must be text", key)),
        }
    }
    if !rule.contains_key("tool") {
        return Err(
            "tool is required: the agent tool this guardrail watches (Bash, WebFetch…)".into(),
        );
    }
    Ok(rule)
}

fn id_arg(body: &Value) -> Result<String, String> {
    body.get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "id must be the id of a guardrail".to_string())
}

/// `POST` creates (`{server, tool, match?, use?, why?, mode?}`), `PUT` edits
/// (`{id, tool, match?, use?, why?}`), `DELETE` removes (`{id}`).
pub fn parse_rule_edit(method: &str, body: &Value) -> Result<RuleEdit, String> {
    match method {
        "POST" => Ok(RuleEdit::Create {
            server: body
                .get("server")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("server is required")?
                .to_string(),
            rule: rule_fields(body, true)?,
        }),
        "PUT" => Ok(RuleEdit::Update {
            id: id_arg(body)?,
            rule: rule_fields(body, false)?,
        }),
        "DELETE" => Ok(RuleEdit::Delete { id: id_arg(body)? }),
        other => Err(format!("{} is not supported here", other)),
    }
}

/// One rule checked on its own, as the hook will read it: the error names the field.
fn check_rule(server: &str, rule: &Map<String, Value>) -> Result<(), String> {
    let probe = json!({ "mcpServers": { server: { "command": "x", "routes": [rule] } } });
    crate::routing::parse(&probe).map(|_| ())
}

/// Places of every rule with this id: (server, index in its `routes`).
fn places(config: &mut Value, id: &str) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for (server, entry) in servers_mut(config).into_iter().flatten() {
        let Some(rules) = entry.get("routes").and_then(Value::as_array) else {
            continue;
        };
        for (index, rule) in rules.iter().enumerate() {
            let tool = rule.get("tool").and_then(Value::as_str).map(str::trim);
            let pattern = rule.get("match").and_then(Value::as_str).map(str::trim);
            if tool.is_some_and(|tool| route_id(server, tool, pattern) == id) {
                found.push((server.clone(), index));
            }
        }
    }
    found
}

/// What the edit is, for the audit log.
pub fn rule_audit_action(edit: &RuleEdit) -> String {
    match edit {
        RuleEdit::Create { server, .. } => format!("guardrails:create:{}", server),
        RuleEdit::Update { id, .. } => format!("guardrails:edit:{}", id),
        RuleEdit::Delete { id } => format!("guardrails:delete:{}", id),
    }
}

/// Applies `edit` to `config`. `weakened` lists what stops being checked: a removed rule, or
/// an edited one that no longer watches what it did (an edit that keeps the tool and the
/// expression only changes where the agent is sent and why).
pub fn apply_rule(config: &mut Value, edit: &RuleEdit) -> Result<Applied, String> {
    let before = snapshot(config, true)?;
    match edit {
        RuleEdit::Create { server, rule } => {
            check_rule(server, rule)?;
            let entry = servers_mut(config)
                .and_then(|servers| servers.get_mut(server))
                .and_then(Value::as_object_mut)
                .ok_or_else(|| format!("no server named {} in config.json", server))?;
            let tool = rule.get("tool").and_then(Value::as_str).unwrap_or_default();
            let pattern = rule.get("match").and_then(Value::as_str);
            let id = route_id(server, tool, pattern);
            if before.0.contains_key(&id) {
                return Err(format!(
                    "{} already has a guardrail on this tool and expression ({})",
                    server, id
                ));
            }
            let routes = entry.entry("routes").or_insert_with(|| json!([]));
            let Some(routes) = routes.as_array_mut() else {
                return Err(format!("{}: routes must be a list", server));
            };
            routes.push(Value::Object(rule.clone()));
        }
        RuleEdit::Update { id, rule } => {
            let found = places(config, id);
            if found.is_empty() {
                return Err(format!("no guardrail with the id {}", id));
            }
            for (server, index) in found {
                check_rule(&server, rule)?;
                let slot = &mut servers_mut(config).expect("found above")[&server]["routes"][index];
                let mut updated = rule.clone();
                if let Some(mode) = slot.get("mode") {
                    updated.insert("mode".into(), mode.clone());
                }
                *slot = Value::Object(updated);
            }
        }
        RuleEdit::Delete { id } => {
            let mut found = places(config, id);
            if found.is_empty() {
                return Err(format!("no guardrail with the id {}", id));
            }
            // From the last index, so the others keep their place.
            found.sort_by_key(|place| std::cmp::Reverse(place.1));
            for (server, index) in found {
                let entry = &mut servers_mut(config).expect("found above")[&server];
                if let Some(routes) = entry.get_mut("routes").and_then(Value::as_array_mut) {
                    routes.remove(index);
                    if routes.is_empty() {
                        if let Some(entry) = entry.as_object_mut() {
                            entry.remove("routes");
                        }
                    }
                }
            }
        }
    }
    let after = snapshot(config, true)?;
    Ok(Applied {
        changed: true,
        weakened: weakened_from(&before, &after),
    })
}

/// Names of the servers a guardrail can be added to (every entry of config.json except
/// notes and McpHub itself), with whether each is disabled.
pub fn server_names(config: &Value) -> Vec<Value> {
    let servers = config
        .get("mcpServers")
        .or_else(|| config.get("servers"))
        .and_then(Value::as_object);
    let mut names: Vec<Value> = servers
        .into_iter()
        .flatten()
        .filter(|(name, entry)| {
            !name.starts_with('_') && entry.is_object() && !crate::config::is_self(name, entry)
        })
        .map(|(name, entry)| {
            json!({
                "name": name,
                "disabled": entry.get("disabled").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect();
    names.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Value {
        json!({ "mcpServers": {
            "phonesimulator": { "command": "x", "routes": [
                { "tool": "Bash", "match": "^xcrun\\s+simctl\\b", "use": "screenshot" }
            ]},
            "cf-orchestrator": { "command": "x", "routes": [
                { "tool": "Bash", "match": "wrangler\\s+(deploy|pages)", "use": "deploy" },
                { "tool": "WebFetch", "match": "[a-z]+\\d{2}" }
            ]}
        }})
    }

    fn id(config: &Value, server: &str, index: usize) -> String {
        let rule = &config["mcpServers"][server]["routes"][index];
        route_id(
            server,
            rule["tool"].as_str().unwrap(),
            rule["match"].as_str(),
        )
    }

    #[test]
    fn rien_d_ecrit_veut_dire_auto_partout() {
        let config = config();
        let settings = settings(&config).unwrap();
        assert_eq!(settings, GuardSettings::default());
        let routes = active(&config, &settings).unwrap();
        assert_eq!(routes.len(), 3);
        assert!(routes.iter().all(|r| r.effective == GuardMode::Auto));
        assert!(!weakened(&settings, &routes));
        assert!(settings_err(
            json!({ "settings": { "routeGuard": { "mode": "maybe" } } })
        ));
        assert!(settings_err(
            json!({ "settings": { "routeGuard": { "other": 1 } } })
        ));
    }

    fn settings_err(config: Value) -> bool {
        settings(&config).is_err()
    }

    #[test]
    fn mots_simples_pour_ce_qui_est_bloque() {
        let view = view(&config()).unwrap();
        let rows: Vec<&Value> = view["servers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["routes"].as_array().unwrap())
            .collect();
        assert_eq!(
            rows[0]["blocks"],
            "Shell commands starting with “wrangler deploy” or “wrangler pages”"
        );
        assert_eq!(rows[1]["blocks"], "Some web pages");
        assert_eq!(
            rows[2]["blocks"],
            "Shell commands starting with “xcrun simctl”"
        );
        assert_eq!(rows[2]["sendsTo"], "phonesimulator, tool screenshot");
    }

    #[test]
    fn affaiblir_et_renforcer_se_distinguent() {
        let mut config = config();
        let simctl = id(&config, "phonesimulator", 0);
        // Une règle à Off : plus faible.
        let applied = apply(
            &mut config,
            &parse_change(&json!({ "target": simctl, "mode": "off" })).unwrap(),
        )
        .unwrap();
        assert!(applied.changed);
        assert_eq!(applied.weakened.len(), 1);
        assert!(
            applied.weakened[0].contains("xcrun simctl"),
            "{:?}",
            applied
        );
        assert_eq!(
            config["mcpServers"]["phonesimulator"]["routes"][0]["mode"],
            "off"
        );
        // Retour à Auto : plus fort, rien à confirmer.
        let applied = apply(
            &mut config,
            &parse_change(&json!({ "target": simctl, "mode": "default" })).unwrap(),
        )
        .unwrap();
        assert!(applied.weakened.is_empty());
        assert!(config["mcpServers"]["phonesimulator"]["routes"][0]
            .get("mode")
            .is_none());
        // Global à Ask : trois règles plus faibles ; la seconde passe coupée aussi.
        let applied = apply(
            &mut config,
            &parse_change(&json!({ "target": "all", "mode": "ask" })).unwrap(),
        )
        .unwrap();
        assert_eq!(applied.weakened.len(), 3);
        let applied = apply(
            &mut config,
            &parse_change(&json!({ "target": "engine", "mode": "off" })).unwrap(),
        )
        .unwrap();
        assert_eq!(applied.weakened, vec!["the automatic second pass: off"]);
        assert_eq!(
            config["settings"]["routeGuard"],
            json!({ "mode": "ask", "engine": false })
        );
        // Une règle remise à Auto sous un global à Ask : plus forte.
        let applied = apply(
            &mut config,
            &parse_change(&json!({ "target": simctl, "mode": "auto" })).unwrap(),
        )
        .unwrap();
        assert!(applied.weakened.is_empty() && applied.changed);
    }

    #[test]
    fn regle_d_un_serveur_desactive_et_serveur_coupe_comptent_comme_affaiblis() {
        let mut config = config();
        config["mcpServers"]["phonesimulator"]["disabled"] = json!(true);
        let simctl = id(&config, "phonesimulator", 0);
        // La règle ne tourne pas aujourd'hui, mais tournera à Off une fois le serveur réactivé.
        let applied = apply(
            &mut config,
            &parse_change(&json!({ "target": simctl, "mode": "off" })).unwrap(),
        )
        .unwrap();
        assert_eq!(applied.weakened.len(), 1, "{:?}", applied);
        // Désactiver ou retirer un serveur qui porte des règles : affaiblissement.
        let before = super::tests::config();
        let mut after = before.clone();
        after["mcpServers"]["cf-orchestrator"]["disabled"] = json!(true);
        let weakened = weakened_between(&before, &after).unwrap();
        assert_eq!(weakened.len(), 2, "{:?}", weakened);
        assert!(weakened[0].ends_with("no longer checked"), "{:?}", weakened);
        after["mcpServers"]
            .as_object_mut()
            .unwrap()
            .remove("cf-orchestrator");
        assert_eq!(weakened_between(&before, &after).unwrap().len(), 2);
        // Une règle déjà à Off qui disparaît n'affaiblit rien ; un serveur sans règle non plus.
        let mut off = before.clone();
        off["mcpServers"]["phonesimulator"]["routes"][0]["mode"] = json!("off");
        let mut gone = off.clone();
        gone["mcpServers"]
            .as_object_mut()
            .unwrap()
            .remove("phonesimulator");
        assert!(weakened_between(&off, &gone).unwrap().is_empty());
    }

    #[test]
    fn creer_modifier_supprimer_une_regle() {
        let mut config = config();
        // Création : contrôlée comme le hook la lira, jamais en double.
        let create = parse_rule_edit(
            "POST",
            &json!({ "server": "phonesimulator", "tool": "Bash", "match": "^idb\\b", "use": "", "why": " Use PhoneSimulator. " }),
        )
        .unwrap();
        let applied = apply_rule(&mut config, &create).unwrap();
        assert!(applied.weakened.is_empty());
        let rules = config["mcpServers"]["phonesimulator"]["routes"]
            .as_array()
            .unwrap();
        assert_eq!(
            rules[1],
            json!({ "tool": "Bash", "match": "^idb\\b", "why": "Use PhoneSimulator." })
        );
        assert!(apply_rule(&mut config, &create).is_err());
        let bad = parse_rule_edit(
            "POST",
            &json!({ "server": "phonesimulator", "tool": "Bash", "match": "(" }),
        )
        .unwrap();
        assert!(apply_rule(&mut config, &bad).unwrap_err().contains("match"));
        let nowhere =
            parse_rule_edit("POST", &json!({ "server": "nope", "tool": "Bash" })).unwrap();
        assert!(apply_rule(&mut config, &nowhere).is_err());
        assert!(parse_rule_edit("POST", &json!({ "server": "x" })).is_err());

        // Modifier la raison ou la destination : rien n'est affaibli, le mode est gardé.
        let simctl = id(&config, "phonesimulator", 0);
        config["mcpServers"]["phonesimulator"]["routes"][0]["mode"] = json!("ask");
        let reword = parse_rule_edit(
            "PUT",
            &json!({ "id": simctl, "tool": "Bash", "match": "^xcrun\\s+simctl\\b", "use": "sim_device", "why": "New reason." }),
        )
        .unwrap();
        assert!(apply_rule(&mut config, &reword)
            .unwrap()
            .weakened
            .is_empty());
        let rule = &config["mcpServers"]["phonesimulator"]["routes"][0];
        assert_eq!(
            (rule["use"].as_str(), rule["mode"].as_str()),
            (Some("sim_device"), Some("ask"))
        );
        // Changer l'expression : l'ancienne n'est plus surveillée, c'est un affaiblissement.
        let narrow = parse_rule_edit(
            "PUT",
            &json!({ "id": simctl, "tool": "Bash", "match": "^xcrun\\s+simctl\\s+io\\b" }),
        )
        .unwrap();
        assert_eq!(apply_rule(&mut config, &narrow).unwrap().weakened.len(), 1);

        // Supprimer : affaiblissement, et une liste vide disparaît de la fiche du serveur.
        let narrowed = id(&config, "phonesimulator", 0);
        let idb = id(&config, "phonesimulator", 1);
        for target in [narrowed, idb] {
            let delete = parse_rule_edit("DELETE", &json!({ "id": target })).unwrap();
            assert_eq!(apply_rule(&mut config, &delete).unwrap().weakened.len(), 1);
        }
        assert!(config["mcpServers"]["phonesimulator"]
            .get("routes")
            .is_none());
        let gone = parse_rule_edit("DELETE", &json!({ "id": "abcdef0123" })).unwrap();
        assert!(apply_rule(&mut config, &gone).is_err());
    }

    #[test]
    fn demandes_invalides_refusees() {
        for args in [
            json!({ "target": "engine", "mode": "ask" }),
            json!({ "target": "all", "mode": "default" }),
            json!({ "target": "all" }),
            json!({ "target": "nope!", "mode": "off" }),
        ] {
            assert!(parse_change(&args).is_err(), "{}", args);
        }
        let mut config = config();
        let unknown = parse_change(&json!({ "target": "abcdef0123", "mode": "off" })).unwrap();
        assert!(apply(&mut config, &unknown).is_err());
        assert_eq!(config, super::tests::config());
    }
}
