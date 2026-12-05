//! Automatic tool/server suggestions on unknown names, qualified tool splitting (`server.tool`),
//! and lean input-schema attachment on argument validation errors.
//!
//! Direct port of `client/index.js` lines 1818-2150.

use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

const UNKNOWN_SUGGESTION_COUNT: usize = 5;
const ARGUMENT_SCHEMA_MAX_CHARS: usize = 6_000;
const JS_MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

const SCHEMA_NOISE_KEYS: &[&str] = &[
    "$schema",
    "$id",
    "$comment",
    "title",
    "examples",
    "default",
    "additionalProperties",
    "propertyNames",
];

fn unknown_tool_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bUnknown tool '([^']+)' on server '([^']+)'").unwrap())
}

fn close_tools_named_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bDid you mean: ").unwrap())
}

fn unknown_server_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bUnknown server:? '?([^'\s]+)'?").unwrap())
}

fn argument_error_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)-32602\b|\binvalid (?:arguments?|params?|parameters?|input)\b|\bvalidation errors?\b|\bunknown (?:arguments?|keys?|fields?|parameters?)\b|\bunrecognized[_ ]keys?\b|\bmissing (?:required )?(?:argument|parameter|field|property)\b|\brequired (?:argument|parameter|field|property)\b|\bexpected \w+, received \w+\b",
        )
        .unwrap()
    })
}

pub fn is_unknown_server_text(text: &str) -> bool {
    unknown_server_re().is_match(text)
}

/// Splits `(server, tool)` supporting qualified tool names like `"supabase.execute_sql"` or
/// `"MemoryPilot/recall"` when `server` is omitted.
pub fn split_qualified_tool(server: Option<&str>, tool: &str) -> Result<(String, String), String> {
    if let Some(s) = server.filter(|s| !s.is_empty()) {
        return Ok((s.to_string(), tool.to_string()));
    }
    let pos = tool.find('/').or_else(|| tool.find('.'));
    let Some(at) = pos else {
        return Err("Missing server: pass server, or write tool as \"server.tool\".".to_string());
    };
    if at == 0 || at + 1 >= tool.len() {
        return Err("Missing server: pass server, or write tool as \"server.tool\".".to_string());
    }
    Ok((tool[..at].to_string(), tool[at + 1..].to_string()))
}

/// Cached reader for `schema-cache.json` keyed by mtime.
#[derive(Debug)]
pub struct SchemaCacheReader {
    path: PathBuf,
    last_mtime_nanos: Option<u128>,
    servers: Map<String, Value>,
    ordered_servers: Option<super::ordered_json::OrderedValue>,
}

impl SchemaCacheReader {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_mtime_nanos: None,
            servers: Map::new(),
            ordered_servers: None,
        }
    }

    pub fn read_servers(&mut self) -> Result<&Map<String, Value>, std::io::Error> {
        let meta = std::fs::metadata(&self.path)?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        if self.last_mtime_nanos != Some(mtime) {
            let text = std::fs::read_to_string(&self.path)?;
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            self.servers = parsed
                .get("servers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            self.ordered_servers = super::ordered_json::OrderedValue::parse(&text)
                .ok()
                .and_then(|v| v.get("servers").cloned());
            self.last_mtime_nanos = Some(mtime);
        }
        Ok(&self.servers)
    }

    pub fn cached_input_schema(
        &mut self,
        server: &str,
        tool: &str,
    ) -> Option<super::ordered_json::OrderedValue> {
        let _ = self.read_servers().ok()?;
        let servers = self.ordered_servers.as_ref()?.as_object()?;
        let target_key = super::projects::server_key(server);
        let (_, tools_val) = servers
            .iter()
            .find(|(name, _)| super::projects::server_key(name) == target_key)?;
        let tools = tools_val.as_array()?;
        let found = tools
            .iter()
            .find(|item| item.get("name").and_then(|v| v.as_str()) == Some(tool))
            .or_else(|| {
                let lower = tool.to_lowercase();
                tools.iter().find(|item| {
                    item.get("name")
                        .and_then(|v| v.as_str())
                        .is_some_and(|n| n.to_lowercase() == lower)
                })
            })?;
        found.get("inputSchema").cloned()
    }
}

fn tokenize(value: &str) -> Vec<String> {
    let mut expanded = String::with_capacity(value.len() + 8);
    let chars: Vec<char> = value.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if idx > 0
            && (chars[idx - 1].is_ascii_lowercase() || chars[idx - 1].is_ascii_digit())
            && ch.is_ascii_uppercase()
        {
            expanded.push(' ');
        }
        expanded.push(ch.to_ascii_lowercase());
    }
    expanded
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn levenshtein(left: &str, right: &str) -> usize {
    if left == right {
        return 0;
    }
    let l: Vec<char> = left.chars().collect();
    let r: Vec<char> = right.chars().collect();
    let mut prev: Vec<usize> = (0..=r.len()).collect();
    for (i, &lc) in l.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, &rc) in r.iter().enumerate() {
            let cost = usize::from(lc != rc);
            cur.push((prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost));
        }
        prev = cur;
    }
    prev[r.len()]
}

pub fn name_similarity(query: &str, candidate: &str) -> f64 {
    let nq = query.to_lowercase();
    let nc = candidate.to_lowercase();
    let max_len = nq.chars().count().max(nc.chars().count()).max(1) as f64;
    let edit_score = 1.0 - (levenshtein(&nq, &nc) as f64 / max_len);

    let qt = tokenize(query);
    let ct = tokenize(candidate);
    let mut overlap = 0usize;
    for token in &qt {
        if ct.iter().any(|other| {
            other == token
                || other.starts_with(token.as_str())
                || token.starts_with(other.as_str())
                || levenshtein(token, other) <= 1
        }) {
            overlap += 1;
        }
    }
    let token_score = overlap as f64 / qt.len().max(ct.len()).max(1) as f64;
    edit_score.max(token_score * 0.9)
}

fn short_description(description: Option<&str>) -> String {
    let compact: String = description
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if compact.chars().count() > 120 {
        let cut: String = compact.chars().take(120).collect();
        format!("{cut}…")
    } else {
        compact
    }
}

/// Attaches ranked tool/server suggestions when an error reports an unknown tool or server.
/// Returns `(enriched_result, served_suggestion)`.
pub fn with_unknown_suggestions(
    result: Value,
    server: &str,
    tool: &str,
    visible: impl Fn(&str) -> bool,
    cache: &mut SchemaCacheReader,
) -> (Value, bool) {
    if result.get("isError").and_then(Value::as_bool) != Some(true) {
        return (result, false);
    }
    let text = super::shaping::extract_text(&result);
    let unknown_tool = unknown_tool_re().is_match(&text);
    let unknown_server = unknown_server_re().is_match(&text);
    if !unknown_tool && !unknown_server {
        return (result, false);
    }
    if unknown_tool && close_tools_named_re().is_match(&text) {
        return (result, false);
    }

    let Ok(servers) = cache.read_servers() else {
        return (result, false);
    };

    struct Candidate {
        server: String,
        tool: String,
        description: String,
        score: f64,
    }

    let rank = |raw: Vec<(String, String, String)>| -> Vec<Value> {
        let mut scored: Vec<Candidate> = raw
            .into_iter()
            .filter(|(srv, _, _)| visible(srv))
            .map(|(srv, t, desc)| {
                let score = name_similarity(tool, &t);
                Candidate {
                    server: srv,
                    tool: t,
                    description: desc,
                    score,
                }
            })
            .filter(|c| c.score >= 0.4)
            .collect();
        scored.sort_by(|a, b| b.score.total_cmp(&a.score));
        scored
            .into_iter()
            .take(UNKNOWN_SUGGESTION_COUNT)
            .map(|c| {
                json!({
                    "server": c.server,
                    "tool": c.tool,
                    "description": c.description
                })
            })
            .collect()
    };

    let mut payload = Map::new();
    payload.insert("error".to_string(), Value::String(text));

    let suggestions = if unknown_tool {
        let raw = servers
            .get(server)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let name = item.get("name")?.as_str()?;
                        Some((
                            server.to_string(),
                            name.to_string(),
                            short_description(item.get("description").and_then(Value::as_str)),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        rank(raw)
    } else {
        let mut sim_servers: Vec<(String, f64)> = servers
            .keys()
            .filter(|name| visible(name))
            .map(|name| (name.clone(), name_similarity(server, name)))
            .filter(|(_, score)| *score >= 0.4)
            .collect();
        sim_servers.sort_by(|a, b| b.1.total_cmp(&a.1));
        let similar: Vec<Value> = sim_servers
            .into_iter()
            .take(UNKNOWN_SUGGESTION_COUNT)
            .map(|(name, _)| Value::String(name))
            .collect();
        payload.insert("similarServers".to_string(), Value::Array(similar));

        let mut all = Vec::new();
        for (srv_name, tools_val) in servers {
            if let Some(items) = tools_val.as_array() {
                for item in items {
                    if let Some(name) = item.get("name").and_then(Value::as_str) {
                        all.push((
                            srv_name.clone(),
                            name.to_string(),
                            short_description(item.get("description").and_then(Value::as_str)),
                        ));
                    }
                }
            }
        }
        rank(all)
    };

    let hint = if !suggestions.is_empty() {
        "Retry mcphub_call with one of these tools. Use mcphub_search with expand=true if you need the input schema."
    } else {
        "No similar tool found. Use mcphub_search with a task description."
    };
    payload.insert("suggestions".to_string(), Value::Array(suggestions));
    payload.insert("hint".to_string(), Value::String(hint.to_string()));

    (
        super::shaping::text_result(Value::Object(payload).to_string(), true),
        true,
    )
}

fn lean_schema(
    schema: &super::ordered_json::OrderedValue,
    nested_descriptions: bool,
    depth: usize,
) -> super::ordered_json::OrderedValue {
    use super::ordered_json::OrderedValue;
    match schema {
        OrderedValue::Array(items) => OrderedValue::Array(
            items
                .iter()
                .map(|i| lean_schema(i, nested_descriptions, depth))
                .collect(),
        ),
        OrderedValue::Object(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                if SCHEMA_NOISE_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if (key == "maximum" || key == "minimum")
                    && value
                        .as_f64()
                        .is_some_and(|n| (n.abs() - JS_MAX_SAFE_INTEGER).abs() < 1.0)
                {
                    continue;
                }
                if key == "description" && !nested_descriptions && depth > 1 {
                    continue;
                }
                if key == "properties" {
                    if let Some(props) = value.as_object() {
                        let mut pmap = Vec::with_capacity(props.len());
                        for (pname, pval) in props {
                            pmap.push((
                                pname.clone(),
                                lean_schema(pval, nested_descriptions, depth + 1),
                            ));
                        }
                        out.push((key.clone(), OrderedValue::Object(pmap)));
                        continue;
                    }
                }
                if matches!(key.as_str(), "items" | "anyOf" | "oneOf" | "allOf") {
                    out.push((key.clone(), lean_schema(value, nested_descriptions, depth)));
                } else {
                    out.push((key.clone(), value.clone()));
                }
            }
            OrderedValue::Object(out)
        }
        other => other.clone(),
    }
}

fn argument_schema_text(schema: &super::ordered_json::OrderedValue) -> String {
    use super::ordered_json::OrderedValue;
    let full = lean_schema(schema, true, 0).to_json_string();
    if full.chars().count() <= ARGUMENT_SCHEMA_MAX_CHARS {
        return full;
    }
    let compact = lean_schema(schema, false, 0).to_json_string();
    if compact.chars().count() <= ARGUMENT_SCHEMA_MAX_CHARS {
        return compact;
    }
    let mut args_map = Vec::new();
    if let Some(props) = schema.get("properties").and_then(OrderedValue::as_object) {
        for (name, prop) in props {
            let ty = prop
                .get("type")
                .cloned()
                .unwrap_or_else(|| OrderedValue::String("any".to_string()));
            args_map.push((name.clone(), ty));
        }
    }
    let mut summary = Vec::new();
    summary.push(("arguments".to_string(), OrderedValue::Object(args_map)));
    if let Some(req) = schema.get("required").filter(|v| v.as_array().is_some()) {
        summary.push(("required".to_string(), req.clone()));
    }
    summary.push((
        "note".to_string(),
        OrderedValue::String(
            "Schema too large to show here: mcphub_search with this server, the tool name as query and expand=true returns it in full."
                .to_string(),
        ),
    ));
    OrderedValue::Object(summary).to_json_string()
}

/// Attaches a tool's signature or lean `inputSchema` when a call fails with an argument error.
pub fn with_argument_schema(
    mut result: Value,
    server: &str,
    tool: &str,
    refused_schema: Option<&super::ordered_json::OrderedValue>,
    refused_signature: Option<&str>,
    cache: &mut SchemaCacheReader,
) -> Value {
    if result.get("isError").and_then(Value::as_bool) != Some(true) {
        return result;
    }
    let text = super::shaping::extract_text(&result);
    if !argument_error_re().is_match(&text)
        || unknown_tool_re().is_match(&text)
        || unknown_server_re().is_match(&text)
    {
        return result;
    }

    let appended = if let Some(sig) = refused_signature.filter(|s| !s.is_empty()) {
        format!("Signature (? = optional): {sig}")
    } else {
        let cached;
        let schema = match refused_schema {
            Some(s) => s,
            None => {
                cached = cache.cached_input_schema(server, tool);
                match cached.as_ref() {
                    Some(s) => s,
                    None => return result,
                }
            }
        };
        if schema.as_object().is_none() {
            return result;
        }
        format!(
            "Input schema of {server}/{tool}: {}",
            argument_schema_text(schema)
        )
    };

    if let Some(obj) = result.as_object_mut() {
        let content = obj
            .entry("content".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = content.as_array_mut() {
            arr.push(json!({ "type": "text", "text": appended }));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_qualified_and_similarity_work() {
        assert_eq!(
            split_qualified_tool(Some("supabase"), "list_tables").unwrap(),
            ("supabase".into(), "list_tables".into())
        );
        assert_eq!(
            split_qualified_tool(None, "supabase.execute_sql").unwrap(),
            ("supabase".into(), "execute_sql".into())
        );
        assert_eq!(
            split_qualified_tool(None, "MemoryPilot/recall").unwrap(),
            ("MemoryPilot".into(), "recall".into())
        );
        assert!(split_qualified_tool(None, "list_tables").is_err());

        assert!(name_similarity("recal", "recall") >= 0.8);
        assert!(name_similarity("memory_search", "search_memory") >= 0.85);
    }

    #[test]
    fn unknown_suggestions_and_argument_schema_enrichment() {
        let tmp = std::env::temp_dir().join(format!("mcphub-sugg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let cache_path = tmp.join("schema-cache.json");
        std::fs::write(
            &cache_path,
            json!({
                "servers": {
                    "MemoryPilot": [
                        {
                            "name": "recall",
                            "description": "Recall context",
                            "inputSchema": {
                                "$schema": "http://json-schema.org/draft-07/schema#",
                                "type": "object",
                                "properties": { "hints": { "type": "string" } },
                                "required": ["hints"]
                            }
                        }
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut reader = SchemaCacheReader::new(cache_path);
        assert!(reader.path.ends_with("schema-cache.json"));

        let err_res = super::super::shaping::text_result(
            "Unknown tool 'recal' on server 'MemoryPilot'",
            true,
        );
        let (enriched, served) =
            with_unknown_suggestions(err_res, "MemoryPilot", "recal", |_| true, &mut reader);
        assert!(served);
        assert!(super::super::shaping::extract_text(&enriched).contains("\"recall\""));

        let arg_err = super::super::shaping::text_result(
            "MCP error -32602: missing required argument hints",
            true,
        );
        let with_sig = with_argument_schema(
            arg_err.clone(),
            "MemoryPilot",
            "recall",
            None,
            Some("recall(hints: str)"),
            &mut reader,
        );
        assert!(with_sig["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("Signature (? = optional): recall(hints: str)"));

        let with_schema =
            with_argument_schema(arg_err, "MemoryPilot", "recall", None, None, &mut reader);
        let schema_note = with_schema["content"][1]["text"].as_str().unwrap();
        assert!(schema_note.contains("Input schema of MemoryPilot/recall:"));
        assert!(!schema_note.contains("$schema"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
