//! Compact routing table advertised to agents in server instructions and `mcphub_call`.
//!
//! Direct port of `client/routing.js`.

use std::cmp::Ordering;

use serde_json::Value;

/// Claude Code truncates server instructions and tool descriptions at 2048 bytes.
pub const ROUTING_TEXT_LIMIT: usize = 2000;

/// Clients without Claude Code's 2048-byte cap (such as Cursor) can carry the full routing table.
pub const EXTENDED_ROUTING_TEXT_LIMIT: usize = 4000;

/// Maximum length of a server `intent` line (matches `src/routing.rs`).
pub const INTENT_MAX_CHARS: usize = 100;

/// Maximum tool names appended to each described server when budget permits.
pub const TOOL_NAMES_PER_SERVER: usize = 5;

pub const ROUTING_LEAD: &str = "Servers connected through McpHub, called with mcphub_call. When one covers the task, use it instead of a built-in web, browser, or computer-use tool or a CLI. If none seems to, run mcphub_search before concluding that a capability is missing.";

pub const ROUTING_TOOL_NAME: &str = "mcphub_call";

const SELF_NAMES: &[&str] = &["mcphub", "mcp-hub", "mcp-on-demand"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingServer {
    pub name: String,
    pub intent: Option<String>,
    pub calls: u64,
    pub tools: Vec<String>,
}

fn by_name(left: &str, right: &str) -> Ordering {
    let lower_left = left.to_lowercase();
    let lower_right = right.to_lowercase();
    lower_left.cmp(&lower_right).then_with(|| left.cmp(right))
}

#[derive(Clone)]
struct Entry {
    name: String,
    intent: Option<String>,
    calls: u64,
    tools: Vec<String>,
    shown: usize,
}

fn least_called_index(entries: &[Entry]) -> usize {
    let mut victim = 0usize;
    for idx in 1..entries.len() {
        let candidate = &entries[idx];
        let current = &entries[victim];
        if candidate.calls < current.calls
            || (candidate.calls == current.calls
                && by_name(&candidate.name, &current.name) == Ordering::Greater)
        {
            victim = idx;
        }
    }
    victim
}

pub fn routing_text_limit_for(client_name: Option<&str>) -> usize {
    const CURSOR_PREFIX: &str = "cursor";
    let is_cursor = client_name
        .and_then(|name| name.get(..CURSOR_PREFIX.len()))
        .is_some_and(|start| start.eq_ignore_ascii_case(CURSOR_PREFIX));
    if is_cursor {
        EXTENDED_ROUTING_TEXT_LIMIT
    } else {
        ROUTING_TEXT_LIMIT
    }
}

fn tools_note(entry: &Entry) -> String {
    if entry.shown == 0 {
        String::new()
    } else {
        format!(" (tools: {})", entry.tools[..entry.shown].join(", "))
    }
}

/// Validates and extracts `entry.intent` (single non-empty line, <= `INTENT_MAX_CHARS` chars).
pub fn intent_of(entry: Option<&Value>) -> Option<String> {
    let raw = entry?.get("intent")?.as_str()?;
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > INTENT_MAX_CHARS
        || trimmed.contains('\r')
        || trimmed.contains('\n')
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Builds the routing table fitting within `budget` UTF-8 bytes, or empty string if nothing fits.
pub fn build_routing_table(servers: &[RoutingServer], budget: usize) -> String {
    if servers.is_empty() {
        return String::new();
    }

    let mut described: Vec<Entry> = Vec::new();
    let mut named: Vec<Entry> = Vec::new();
    for server in servers {
        let entry = Entry {
            name: server.name.clone(),
            intent: server.intent.clone(),
            calls: server.calls,
            tools: server
                .tools
                .iter()
                .take(TOOL_NAMES_PER_SERVER)
                .cloned()
                .collect(),
            shown: 0,
        };
        if entry.intent.is_some() {
            described.push(entry);
        } else {
            named.push(entry);
        }
    }
    described.sort_by(|a, b| by_name(&a.name, &b.name));
    named.sort_by(|a, b| by_name(&a.name, &b.name));
    let mut left = 0usize;

    let render = |described: &[Entry], named: &[Entry], left: usize| -> String {
        let mut lines: Vec<String> = Vec::with_capacity(described.len() + 2);
        lines.push(ROUTING_LEAD.to_string());
        for server in described {
            if let Some(intent) = &server.intent {
                lines.push(format!("{}: {}{}", server.name, intent, tools_note(server)));
            }
        }
        let names = named
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let more = if left > 0 {
            let prefix = if names.is_empty() { "" } else { " and " };
            format!("{prefix}{left} more (mcphub_status lists them all)")
        } else {
            String::new()
        };
        if !names.is_empty() || !more.is_empty() {
            let label = if described.is_empty() {
                "Connected"
            } else {
                "Also connected"
            };
            lines.push(format!("{label}: {names}{more}."));
        }
        lines.join("\n")
    };

    while render(&described, &named, left).len() > budget {
        if !described.is_empty() {
            let idx = least_called_index(&described);
            let removed = described.remove(idx);
            named.push(removed);
            named.sort_by(|a, b| by_name(&a.name, &b.name));
        } else if !named.is_empty() {
            let idx = least_called_index(&named);
            named.remove(idx);
            left += 1;
        } else {
            return String::new();
        }
    }

    // Share remaining budget for tool names, prioritizing most-called servers first.
    let mut tool_order: Vec<usize> = (0..described.len()).collect();
    tool_order.sort_by(|&a, &b| {
        described[b]
            .calls
            .cmp(&described[a].calls)
            .then_with(|| by_name(&described[a].name, &described[b].name))
    });
    loop {
        let mut grew = false;
        for &idx in &tool_order {
            if described[idx].shown >= described[idx].tools.len() {
                continue;
            }
            described[idx].shown += 1;
            if render(&described, &named, left).len() > budget {
                described[idx].shown -= 1;
            } else {
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }

    render(&described, &named, left)
}

/// Extracts enabled, visible routing servers from `config.json`.
pub fn routing_servers(
    config: Option<&Value>,
    visible: impl Fn(&str) -> bool,
    calls_of: impl Fn(&str) -> u64,
    tools_of: impl Fn(&str) -> Vec<String>,
) -> Vec<RoutingServer> {
    let Some(root) = config.and_then(Value::as_object) else {
        return Vec::new();
    };
    // `config.mcpServers ?? config.servers` in the JS client: a `null` key falls through too.
    let servers = root
        .get("mcpServers")
        .filter(|value| !value.is_null())
        .or_else(|| root.get("servers"))
        .and_then(Value::as_object);
    let Some(map) = servers else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, entry) in map {
        if name.starts_with('_') {
            continue;
        }
        let lower = name.to_lowercase();
        if SELF_NAMES.contains(&lower.as_str()) {
            continue;
        }
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if !visible(name) {
            continue;
        }
        out.push(RoutingServer {
            name: name.clone(),
            intent: intent_of(Some(entry)),
            calls: calls_of(name),
            tools: tools_of(name),
        });
    }
    out
}

/// Returns true for clients (Claude Code) that surface server instructions directly to the model.
pub fn reads_instructions(client_name: Option<&str>) -> bool {
    const PREFIX: &str = "claude-code";
    // `get` rather than slicing: a client name with a multi-byte character across byte 11 must
    // not panic.
    client_name
        .and_then(|name| name.get(..PREFIX.len()))
        .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
}

/// Appends the routing table to `mcphub_call`'s description for clients that do not show
/// server instructions to their model.
pub fn append_routing_to_call_description(
    description: &str,
    table_beside: impl FnOnce(&str) -> String,
    client_name: Option<&str>,
) -> String {
    if reads_instructions(client_name) {
        return description.to_string();
    }
    let table = table_beside(description);
    if table.is_empty() {
        description.to_string()
    } else {
        format!("{description}\n\n{table}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn srv(name: &str, intent: Option<&str>, calls: u64, tools: &[&str]) -> RoutingServer {
        RoutingServer {
            name: name.to_string(),
            intent: intent.map(ToOwned::to_owned),
            calls,
            tools: tools.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn builder_matches_client_test_routing_js() {
        assert_eq!(build_routing_table(&[], 2000), "");

        let servers = vec![
            srv(
                "supabase",
                Some("Postgres databases: SQL, migrations, logs"),
                3000,
                &[],
            ),
            srv(
                "deepcrawl",
                Some("crawl a site and extract its pages"),
                2,
                &[],
            ),
            srv("Exa", Some("web search"), 0, &[]),
            srv("stripe", None, 40, &[]),
            srv("github", None, 0, &[]),
        ];
        let whole = [
            ROUTING_LEAD,
            "deepcrawl: crawl a site and extract its pages",
            "Exa: web search",
            "supabase: Postgres databases: SQL, migrations, logs",
            "Also connected: github, stripe.",
        ]
        .join("\n");
        assert_eq!(build_routing_table(&servers, 2000), whole);
        let reversed: Vec<_> = servers.iter().cloned().rev().collect();
        assert_eq!(build_routing_table(&reversed, whole.len()), whole);

        assert_eq!(
            build_routing_table(
                &[srv("stripe", None, 0, &[]), srv("github", None, 0, &[])],
                2000
            ),
            format!("{ROUTING_LEAD}\nConnected: github, stripe.")
        );

        // One byte short -> least-called server (`Exa`) drops its intent line first,
        // preserving high-usage servers such as `supabase`.
        assert_eq!(
            build_routing_table(&servers, whole.len() - 1),
            [
                ROUTING_LEAD,
                "deepcrawl: crawl a site and extract its pages",
                "supabase: Postgres databases: SQL, migrations, logs",
                "Also connected: Exa, github, stripe.",
            ]
            .join("\n")
        );

        // Equal usage -> reverse alphabetical tiebreak (`beta` drops before `alpha`).
        let equal_budget = [
            ROUTING_LEAD,
            "alpha: first of the two servers here",
            "beta: second of the two servers here",
        ]
        .join("\n")
        .len()
            - 1;
        assert_eq!(
            build_routing_table(
                &[
                    srv("beta", Some("second of the two servers here"), 7, &[]),
                    srv("alpha", Some("first of the two servers here"), 7, &[]),
                ],
                equal_budget,
            ),
            [
                ROUTING_LEAD,
                "alpha: first of the two servers here",
                "Also connected: beta.",
            ]
            .join("\n")
        );

        // Many servers -> excess dropped least-called first, with count note.
        let many: Vec<_> = (0..60)
            .map(|idx| srv(&format!("server-{idx:02}"), None, idx as u64, &[]))
            .collect();
        let tight_budget = ROUTING_LEAD.len() + 400;
        let tight = build_routing_table(&many, tight_budget);
        assert!(tight.len() <= tight_budget);
        let kept: Vec<_> = many.iter().filter(|s| tight.contains(&s.name)).collect();
        assert!(!kept.is_empty() && kept.len() < many.len());
        assert!(tight.ends_with(&format!(
            " and {} more (mcphub_status lists them all).",
            many.len() - kept.len()
        )));
        assert_eq!(build_routing_table(&many, ROUTING_LEAD.len() + 10), "");
        assert_eq!(build_routing_table(&servers, 10), "");

        // Budget measured in UTF-8 bytes (accent = 2 bytes).
        let accented = [srv("notes", Some("carnets et mémos"), 0, &[])];
        let accented_table = format!("{ROUTING_LEAD}\nnotes: carnets et mémos");
        assert_eq!(
            build_routing_table(&accented, accented_table.len()),
            accented_table
        );
        assert_eq!(
            build_routing_table(&accented, accented_table.chars().count()),
            format!("{ROUTING_LEAD}\nConnected: notes.")
        );

        // Tool names round-robin within budget, capped at TOOL_NAMES_PER_SERVER.
        let with_tools = [
            srv(
                "pdf",
                Some("PDF files"),
                0,
                &["pdf_merge", "pdf_split", "a", "b", "c", "d", "e"],
            ),
            srv("db", Some("SQL"), 0, &["execute_sql"]),
            srv("plain", None, 0, &["hidden_tool"]),
        ];
        assert_eq!(
            build_routing_table(&with_tools, 2000),
            [
                ROUTING_LEAD,
                "db: SQL (tools: execute_sql)",
                "pdf: PDF files (tools: pdf_merge, pdf_split, a, b, c)",
                "Also connected: plain.",
            ]
            .join("\n")
        );
    }

    #[test]
    fn intent_and_config_extraction_match_client_test_routing_js() {
        assert_eq!(
            intent_of(Some(&json!({"intent": "  web search  "}))),
            Some("web search".to_string())
        );
        assert_eq!(
            intent_of(Some(&json!({"intent": "x".repeat(INTENT_MAX_CHARS)}))),
            Some("x".repeat(INTENT_MAX_CHARS))
        );
        for bad in [
            json!({}),
            json!({"intent": ""}),
            json!({"intent": "   "}),
            json!({"intent": 42}),
            json!({"intent": ["web"]}),
            json!({"intent": "two\nlines"}),
            json!({"intent": "x".repeat(INTENT_MAX_CHARS + 1)}),
        ] {
            assert_eq!(intent_of(Some(&bad)), None, "bad={bad}");
        }

        let hub_config = json!({
            "mcpServers": {
                "supabase": { "command": "x", "intent": "Postgres databases" },
                "exa": { "url": "https://example.com/mcp" },
                "retired": { "command": "x", "intent": "gone", "disabled": true },
                "_note": { "command": "x", "intent": "a comment" },
                "McpHub": { "command": "McpHub", "intent": "the hub itself" },
                "broken": "not an entry",
                "secret": { "command": "x", "intent": "closed to this folder" }
            }
        });
        let extracted = routing_servers(
            Some(&hub_config),
            |name| name != "secret",
            |name| if name == "supabase" { 12 } else { 0 },
            |name| {
                if name == "supabase" {
                    vec!["execute_sql".to_string(), "list_tables".to_string()]
                } else {
                    Vec::new()
                }
            },
        );
        assert_eq!(extracted.len(), 2);
        assert!(extracted.contains(&srv(
            "supabase",
            Some("Postgres databases"),
            12,
            &["execute_sql", "list_tables"]
        )));
        assert!(extracted.contains(&srv("exa", None, 0, &[])));

        assert!(reads_instructions(Some("claude-code")));
        assert!(reads_instructions(Some("Claude-Code-CLI")));
        for app in [Some("claude-ai"), Some("cursor-vscode"), Some(""), None] {
            assert!(!reads_instructions(app));
        }

        assert_eq!(ROUTING_TEXT_LIMIT, 2000);
        assert_eq!(ROUTING_TOOL_NAME, "mcphub_call");
        assert_eq!(
            append_routing_to_call_description("Call.", |_| "Table".to_string(), Some("claude-ai")),
            "Call.\n\nTable"
        );
        assert_eq!(
            append_routing_to_call_description(
                "Call.",
                |_| "Table".to_string(),
                Some("claude-code")
            ),
            "Call."
        );
        assert_eq!(
            append_routing_to_call_description("Call.", |_| String::new(), Some("claude-ai")),
            "Call."
        );
    }

    // Ported from client/test-routing.js (the pure builder part), assertions the tests above did
    // not carry over yet.
    #[test]
    fn builder_keeps_most_called_names_and_shares_tool_names_within_budget() {
        // Names that do not fit leave the list least called first: the ones kept are the most
        // called, in order.
        let many: Vec<_> = (0..60)
            .map(|idx| srv(&format!("server-{idx:02}"), None, idx as u64, &[]))
            .collect();
        let tight = build_routing_table(&many, ROUTING_LEAD.len() + 400);
        let kept: Vec<&str> = many
            .iter()
            .filter(|s| tight.contains(&s.name))
            .map(|s| s.name.as_str())
            .collect();
        let expected: Vec<&str> = many[many.len() - kept.len()..]
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(kept, expected, "{tight}");

        // Extended limit applies to Cursor clients while Claude Code / unknown clients stay at 2000.
        assert_eq!(
            routing_text_limit_for(Some("cursor-vscode")),
            EXTENDED_ROUTING_TEXT_LIMIT
        );
        assert_eq!(
            routing_text_limit_for(Some("Cursor")),
            EXTENDED_ROUTING_TEXT_LIMIT
        );
        assert_eq!(
            routing_text_limit_for(Some("claude-code")),
            ROUTING_TEXT_LIMIT
        );
        assert_eq!(
            routing_text_limit_for(Some("claude-ai")),
            ROUTING_TEXT_LIMIT
        );
        assert_eq!(routing_text_limit_for(None), ROUTING_TEXT_LIMIT);

        // Higher-call server receives tool names before a lower-call server that sorts earlier.
        let prioritized = [
            srv("alpha", Some("Rare tool"), 0, &["alpha_run"]),
            srv("rocketwright", Some("Browser"), 500, &["fl_open"]),
        ];
        let bare_prio = [ROUTING_LEAD, "alpha: Rare tool", "rocketwright: Browser"].join("\n");
        let with_rw_tool = [
            ROUTING_LEAD,
            "alpha: Rare tool",
            "rocketwright: Browser (tools: fl_open)",
        ]
        .join("\n");
        assert_eq!(
            build_routing_table(&prioritized, bare_prio.len() + " (tools: fl_open)".len()),
            with_rw_tool
        );

        assert_eq!(TOOL_NAMES_PER_SERVER, 5);
        assert_eq!(INTENT_MAX_CHARS, 100);
        let with_tools = [
            srv(
                "pdf",
                Some("PDF files"),
                0,
                &["pdf_merge", "pdf_split", "a", "b", "c", "d", "e"],
            ),
            srv("db", Some("SQL"), 0, &["execute_sql"]),
            srv("plain", None, 0, &["hidden_tool"]),
        ];
        let bare = [
            ROUTING_LEAD,
            "db: SQL",
            "pdf: PDF files",
            "Also connected: plain.",
        ]
        .join("\n");
        assert_eq!(build_routing_table(&with_tools, bare.len()), bare);
        // Room for one name: the first server by name gets it.
        let one_name = [
            ROUTING_LEAD,
            "db: SQL (tools: execute_sql)",
            "pdf: PDF files",
            "Also connected: plain.",
        ]
        .join("\n");
        assert_eq!(build_routing_table(&with_tools, one_name.len()), one_name);
        assert_eq!(
            build_routing_table(&with_tools, one_name.len() + " (tools: pdf_merge)".len()),
            [
                ROUTING_LEAD,
                "db: SQL (tools: execute_sql)",
                "pdf: PDF files (tools: pdf_merge)",
                "Also connected: plain.",
            ]
            .join("\n")
        );
    }

    #[test]
    fn routing_servers_reads_both_keys_and_ignores_configs_without_servers() {
        assert_eq!(intent_of(None), None);

        let hub_config = json!({
            "mcpServers": {
                "supabase": { "command": "x", "intent": "Postgres databases" },
                "exa": { "url": "https://example.com/mcp" },
                "retired": { "command": "x", "intent": "gone", "disabled": true },
                "_note": { "command": "x", "intent": "a comment" },
                "McpHub": { "command": "McpHub", "intent": "the hub itself" },
                "broken": "not an entry",
                "secret": { "command": "x", "intent": "closed to this folder" }
            }
        });
        let tools_of = |name: &str| {
            if name == "supabase" {
                vec!["execute_sql".to_string(), "list_tables".to_string()]
            } else {
                Vec::new()
            }
        };
        let calls_of = |name: &str| if name == "supabase" { 12 } else { 0 };
        // serde_json keeps object keys sorted (no `preserve_order`), so the servers come out by
        // name rather than in file order as in the JS client; the table sorts them anyway.
        assert_eq!(
            routing_servers(
                Some(&hub_config),
                |name| name != "secret",
                calls_of,
                tools_of
            ),
            vec![
                srv("exa", None, 0, &[]),
                srv(
                    "supabase",
                    Some("Postgres databases"),
                    12,
                    &["execute_sql", "list_tables"]
                ),
            ]
        );
        // The other key the daemon reads; no tool list: none named.
        assert_eq!(
            routing_servers(
                Some(&json!({ "servers": { "exa": { "command": "x" } } })),
                |_| true,
                calls_of,
                |_| Vec::new(),
            ),
            vec![srv("exa", None, 0, &[])]
        );
        // `mcpServers: null` falls through to `servers`, as `??` does in the JS client.
        assert_eq!(
            routing_servers(
                Some(&json!({ "mcpServers": null, "servers": { "exa": { "command": "x" } } })),
                |_| true,
                calls_of,
                |_| Vec::new(),
            ),
            vec![srv("exa", None, 0, &[])]
        );
        let empties = [
            json!({}),
            json!({ "mcpServers": [] }),
            json!({ "mcpServers": "none" }),
        ];
        for empty in &empties {
            assert!(
                routing_servers(Some(empty), |_| true, calls_of, |_| Vec::new()).is_empty(),
                "{empty}"
            );
        }
        assert!(routing_servers(None, |_| true, calls_of, |_| Vec::new()).is_empty());
    }

    #[test]
    fn only_claude_code_reads_instructions_and_others_get_the_table_beside_mcphub_call() {
        for app in [
            Some("claude-ai"),
            Some("cursor-vscode"),
            Some("some-new-app"),
            Some(""),
            None,
        ] {
            assert!(!reads_instructions(app), "{app:?}");
        }
        // A multi-byte character across byte 11 is a name like any other, not a panic.
        assert!(!reads_instructions(Some("claude-codé")));
        assert!(reads_instructions(Some("CLAUDE-CODE")));

        // The table is the one that fits beside the description it follows.
        let mut beside = Vec::new();
        assert_eq!(
            append_routing_to_call_description(
                "Call.",
                |text| {
                    beside.push(text.to_string());
                    "Table".to_string()
                },
                Some("claude-ai"),
            ),
            "Call.\n\nTable"
        );
        assert_eq!(beside, vec!["Call.".to_string()]);
    }
}
