//! Automatic tool/server suggestions on unknown names, qualified tool splitting (`server.tool`),
//! and lean input-schema attachment on argument validation errors.
//!
//! Direct port of `client/index.js` lines 1818-2150.

use std::collections::HashMap;
use std::fmt;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};

use super::usage::{SchemaCatalogMetrics, CURSOR_CATALOG_DESCRIPTION_LIMIT};

/// Reject dependent tab calls before dispatching any sibling, even if a tool is qualified.
pub fn unsafe_batch(calls: &[Value]) -> Option<&'static str> {
    let mut ids = std::collections::HashSet::new();
    let mut tabs = std::collections::HashSet::new();
    for call in calls {
        if let Some(id) = call["id"].as_str() {
            if !id.is_empty() && !ids.insert(id) {
                return Some("Use distinct batch ids. No calls were sent.");
            }
        }
        let Ok((server, _)) =
            split_qualified_tool(call["server"].as_str(), call["tool"].as_str().unwrap_or(""))
        else {
            continue;
        };
        if super::projects::server_key(&server) == "rocketwright" {
            if let Some(tab) = call["arguments"]["tab"].as_str() {
                if !tabs.insert(tab) {
                    return Some("One operation per tab in a parallel batch. Group known safe steps in one fl_act and use its final snapshot. Stop before a decision or submission. No calls were sent.");
                }
            }
        }
    }
    None
}

#[test]
fn navigation_preflight_checks_every_call_before_dispatch() {
    let mut calls = [
        json!({"id":"a","tool":"rocket-wright.fl_act","arguments":{"tab":"t1"}}),
        json!({"id":"b","server":"Rocketwright","tool":"fl_snapshot","arguments":{"tab":"t1"}}),
    ];
    assert!(unsafe_batch(&calls).is_some());
    calls[1]["arguments"]["tab"] = json!("t2");
    assert!(unsafe_batch(&calls).is_none());
    calls[1]["id"] = json!("a");
    assert!(unsafe_batch(&calls).is_some());
}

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
/// Compact summary of one tool from `schema-cache.json` kept in RAM (~40 bytes instead of
/// retaining multi-megabyte JSON Schema DOM trees).
#[derive(Debug, Clone)]
pub struct SlimTool {
    pub name: String,
    pub short_description: String,
}

/// Streaming reader over `schema-cache.json` that keeps only compact `(name, short_description)`
/// entries and precomputed `SchemaCatalogMetrics` in RAM, loading individual `inputSchema`
/// definitions on demand.
pub struct SchemaCacheReader {
    path: PathBuf,
    last_mtime_nanos: Option<u128>,
    servers: HashMap<String, Vec<SlimTool>>,
    metrics_mtime_nanos: Option<u128>,
    catalog_metrics: SchemaCatalogMetrics,
}

impl SchemaCacheReader {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_mtime_nanos: None,
            servers: HashMap::new(),
            metrics_mtime_nanos: None,
            catalog_metrics: SchemaCatalogMetrics::default(),
        }
    }

    fn file_mtime_nanos(&self) -> Result<u128, std::io::Error> {
        let meta = std::fs::metadata(&self.path)?;
        Ok(meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0))
    }

    fn reload_slim_if_needed(&mut self) -> Result<(), std::io::Error> {
        let mtime = self.file_mtime_nanos()?;
        if self.last_mtime_nanos != Some(mtime) {
            let file = std::fs::File::open(&self.path)?;
            let mut de = serde_json::Deserializer::from_reader(BufReader::new(file));
            let servers = SlimSchemaCacheSeed
                .deserialize(&mut de)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            self.servers = servers;
            self.last_mtime_nanos = Some(mtime);
        }
        Ok(())
    }

    pub fn read_servers(&mut self) -> Result<&HashMap<String, Vec<SlimTool>>, std::io::Error> {
        self.reload_slim_if_needed()?;
        Ok(&self.servers)
    }

    pub fn catalog_metrics(&mut self) -> Result<SchemaCatalogMetrics, std::io::Error> {
        let mtime = self.file_mtime_nanos()?;
        if self.metrics_mtime_nanos != Some(mtime) {
            let file = std::fs::File::open(&self.path)?;
            let mut de = serde_json::Deserializer::from_reader(BufReader::new(file));
            let (servers, metrics) = StreamSchemaCacheSeed
                .deserialize(&mut de)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            self.servers = servers;
            self.last_mtime_nanos = Some(mtime);
            self.catalog_metrics = metrics;
            self.metrics_mtime_nanos = Some(mtime);
        }
        Ok(self.catalog_metrics)
    }

    pub fn cached_input_schema(
        &mut self,
        server: &str,
        tool: &str,
    ) -> Option<super::ordered_json::OrderedValue> {
        let file = std::fs::File::open(&self.path).ok()?;
        let mut de = serde_json::Deserializer::from_reader(BufReader::new(file));
        let seed = FindToolSchemaSeed {
            target_server_key: super::projects::server_key(server),
            target_tool: tool,
            target_tool_lower: tool.to_lowercase(),
        };
        seed.deserialize(&mut de).ok().flatten()
    }
}

/// Fast zero-DOM streaming reader used at startup and for unknown-tool suggestions:
/// skips `inputSchema` / `outputSchema` in-place via `IgnoredAny` without allocating `Value`s.
struct SlimSchemaCacheSeed;

impl<'de> DeserializeSeed<'de> for SlimSchemaCacheSeed {
    type Value = HashMap<String, Vec<SlimTool>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct RootVisitor;
        impl<'de> Visitor<'de> for RootVisitor {
            type Value = HashMap<String, Vec<SlimTool>>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("schema-cache.json root object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut servers = HashMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "servers" {
                        servers = map.next_value_seed(SlimServersSeed)?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(servers)
            }
        }
        deserializer.deserialize_any(RootVisitor)
    }
}

struct SlimServersSeed;

impl<'de> DeserializeSeed<'de> for SlimServersSeed {
    type Value = HashMap<String, Vec<SlimTool>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        #[derive(serde::Deserialize)]
        struct SlimToolDe {
            #[serde(default)]
            name: String,
            #[serde(default)]
            description: Option<String>,
        }
        struct ServersVisitor;
        impl<'de> Visitor<'de> for ServersVisitor {
            type Value = HashMap<String, Vec<SlimTool>>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("servers map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut servers = HashMap::new();
                while let Some(server_name) = map.next_key::<String>()? {
                    let entries: Vec<SlimToolDe> = map.next_value().unwrap_or_default();
                    let slim = entries
                        .into_iter()
                        .filter(|e| !e.name.is_empty())
                        .map(|e| SlimTool {
                            name: e.name,
                            short_description: short_description(e.description.as_deref()),
                        })
                        .collect();
                    servers.insert(server_name, slim);
                }
                Ok(servers)
            }
        }
        deserializer.deserialize_any(ServersVisitor)
    }
}

struct StreamSchemaCacheSeed;

impl<'de> DeserializeSeed<'de> for StreamSchemaCacheSeed {
    type Value = (HashMap<String, Vec<SlimTool>>, SchemaCatalogMetrics);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct RootVisitor;
        impl<'de> Visitor<'de> for RootVisitor {
            type Value = (HashMap<String, Vec<SlimTool>>, SchemaCatalogMetrics);

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("schema-cache.json root object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut result = (HashMap::new(), SchemaCatalogMetrics::default());
                while let Some(key) = map.next_key::<String>()? {
                    if key == "servers" {
                        result = map.next_value_seed(StreamServersSeed)?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(result)
            }
        }
        deserializer.deserialize_any(RootVisitor)
    }
}

struct StreamServersSeed;

impl<'de> DeserializeSeed<'de> for StreamServersSeed {
    type Value = (HashMap<String, Vec<SlimTool>>, SchemaCatalogMetrics);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct ServersVisitor;
        impl<'de> Visitor<'de> for ServersVisitor {
            type Value = (HashMap<String, Vec<SlimTool>>, SchemaCatalogMetrics);

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("servers map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut servers = HashMap::new();
                let mut metrics = SchemaCatalogMetrics::default();
                while let Some(server_name) = map.next_key::<String>()? {
                    metrics.server_count += 1;
                    let tools = map.next_value_seed(StreamToolsSeed {
                        server_name: &server_name,
                        metrics: &mut metrics,
                    })?;
                    servers.insert(server_name, tools);
                }
                Ok((servers, metrics))
            }
        }
        deserializer.deserialize_any(ServersVisitor)
    }
}

struct StreamToolsSeed<'a> {
    server_name: &'a str,
    metrics: &'a mut SchemaCatalogMetrics,
}

impl<'de> DeserializeSeed<'de> for StreamToolsSeed<'_> {
    type Value = Vec<SlimTool>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct ToolsVisitor<'a> {
            server_name: &'a str,
            metrics: &'a mut SchemaCatalogMetrics,
        }
        impl<'de> Visitor<'de> for ToolsVisitor<'_> {
            type Value = Vec<SlimTool>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("array of tool entries")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut slim = Vec::new();
                // Deserialize one tool at a time and immediately drop its Value so peak RAM stays
                // under a few KB even for multi-megabyte schema-cache.json files.
                while let Some(tool) = seq.next_element::<Value>()? {
                    self.metrics.tool_count += 1;
                    let tool_name = tool.get("name").and_then(Value::as_str).unwrap_or("");
                    self.metrics.claude_code_name_bytes +=
                        format!("mcp__{}__{tool_name}\n", self.server_name).len();
                    self.metrics.full_schema_bytes +=
                        serde_json::to_string(&tool).map(|s| s.len()).unwrap_or(0);
                    let description = tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let desc_bytes =
                        if description.chars().count() > CURSOR_CATALOG_DESCRIPTION_LIMIT {
                            let prefix: String = description
                                .chars()
                                .take(CURSOR_CATALOG_DESCRIPTION_LIMIT)
                                .collect();
                            format!("{prefix}... [truncated]").len()
                        } else {
                            description.len()
                        };
                    self.metrics.cursor_catalog_bytes += tool_name.len() + desc_bytes + 24;
                    if !tool_name.is_empty() {
                        slim.push(SlimTool {
                            name: tool_name.to_string(),
                            short_description: short_description(Some(description)),
                        });
                    }
                }
                Ok(slim)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
        }
        deserializer.deserialize_any(ToolsVisitor {
            server_name: self.server_name,
            metrics: self.metrics,
        })
    }
}

struct FindToolSchemaSeed<'a> {
    target_server_key: String,
    target_tool: &'a str,
    target_tool_lower: String,
}

impl<'de> DeserializeSeed<'de> for FindToolSchemaSeed<'_> {
    type Value = Option<super::ordered_json::OrderedValue>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct RootVisitor<'a>(FindToolSchemaSeed<'a>);
        impl<'de> Visitor<'de> for RootVisitor<'_> {
            type Value = Option<super::ordered_json::OrderedValue>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("schema-cache.json root object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut found = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "servers" && found.is_none() {
                        found = map.next_value_seed(FindServerSchemaSeed {
                            target_server_key: &self.0.target_server_key,
                            target_tool: self.0.target_tool,
                            target_tool_lower: &self.0.target_tool_lower,
                        })?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(found)
            }
        }
        deserializer.deserialize_any(RootVisitor(self))
    }
}

struct FindServerSchemaSeed<'a> {
    target_server_key: &'a str,
    target_tool: &'a str,
    target_tool_lower: &'a str,
}

impl<'de> DeserializeSeed<'de> for FindServerSchemaSeed<'_> {
    type Value = Option<super::ordered_json::OrderedValue>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct ServersVisitor<'a>(FindServerSchemaSeed<'a>);
        impl<'de> Visitor<'de> for ServersVisitor<'_> {
            type Value = Option<super::ordered_json::OrderedValue>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("servers map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut found = None;
                while let Some(server_name) = map.next_key::<String>()? {
                    if found.is_none()
                        && super::projects::server_key(&server_name) == self.0.target_server_key
                    {
                        found = map.next_value_seed(FindToolInArraySeed {
                            target_tool: self.0.target_tool,
                            target_tool_lower: self.0.target_tool_lower,
                        })?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(found)
            }
        }
        deserializer.deserialize_any(ServersVisitor(self))
    }
}

struct FindToolInArraySeed<'a> {
    target_tool: &'a str,
    target_tool_lower: &'a str,
}

impl<'de> DeserializeSeed<'de> for FindToolInArraySeed<'_> {
    type Value = Option<super::ordered_json::OrderedValue>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct ArrayVisitor<'a>(FindToolInArraySeed<'a>);
        impl<'de> Visitor<'de> for ArrayVisitor<'_> {
            type Value = Option<super::ordered_json::OrderedValue>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("array of tool entries")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut exact = None;
                let mut case_fold = None;
                while let Some(entry) = seq.next_element::<super::ordered_json::OrderedValue>()? {
                    let Some(name) = entry.get("name").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if name == self.0.target_tool {
                        exact = entry.get("inputSchema").cloned();
                    } else if case_fold.is_none() && name.to_lowercase() == self.0.target_tool_lower
                    {
                        case_fold = entry.get("inputSchema").cloned();
                    }
                }
                Ok(exact.or(case_fold))
            }
        }
        deserializer.deserialize_any(ArrayVisitor(self))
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
    payload.insert("error".to_string(), Value::String(text.into_owned()));

    let suggestions = if unknown_tool {
        let raw = servers
            .get(server)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        (
                            server.to_string(),
                            item.name.clone(),
                            item.short_description.clone(),
                        )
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
        for (srv_name, items) in servers {
            for item in items {
                all.push((
                    srv_name.clone(),
                    item.name.clone(),
                    item.short_description.clone(),
                ));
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
