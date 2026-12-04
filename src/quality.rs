//! Call quality for the Measures tab of the dashboard: how often an agent's call works the
//! first time, the mistakes that cost it a round trip, the ones McpHub fixed for it, how long
//! calls take, and what searches put in the context.
//!
//! Read on demand from the audit log (`audit.jsonl` and its rotated files) and from the
//! client's `client-usage-stats.json` (searches per day). Nothing is written. The audit log
//! rotates: what it no longer holds is not counted, and the report says from which day it reads.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

/// Tools listed with the mistakes they drew, at most.
const TOP_TOOLS: usize = 10;

/// A mistake of the caller that cost a round trip: the call never reached the tool, or the
/// tool refused its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mistake {
    /// An argument the tool does not declare.
    Argument,
    /// A value of the wrong type or format, refused by the tool's own validation.
    Format,
    /// A tool name the server does not have.
    Tool,
    /// A server name McpHub does not know.
    Server,
}

impl Mistake {
    fn key(self) -> &'static str {
        match self {
            Mistake::Argument => "argument",
            Mistake::Format => "format",
            Mistake::Tool => "tool",
            Mistake::Server => "server",
        }
    }
}

/// The mistake an error message tells of, if it is one of the caller's.
pub fn mistake_of(error: &str) -> Option<Mistake> {
    let lower = error.to_lowercase();
    if lower.starts_with("unknown argument") {
        return Some(Mistake::Argument);
    }
    if lower.contains("unknown tool") {
        return Some(Mistake::Tool);
    }
    if lower.contains("unknown server") || lower.contains("serveur inconnu") {
        return Some(Mistake::Server);
    }
    const FORMAT: &[&str] = &[
        "input validation error",
        "invalid arguments",
        "invalid params",
        "invalid input",
        "zoderror",
        "invalid_type",
        "invalid option",
        "validation error",
        "missing required",
        "is a required property",
        "field required",
    ];
    FORMAT
        .iter()
        .any(|needle| lower.contains(needle))
        .then_some(Mistake::Format)
}

#[derive(Deserialize)]
struct Line {
    ts: String,
    #[serde(default)]
    server: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    renamed_arguments: Option<Vec<String>>,
    #[serde(default)]
    coerced_arguments: Option<Vec<String>>,
}

#[derive(Default)]
struct Day {
    attempts: u64,
    mistakes: BTreeMap<&'static str, u64>,
    renamed: u64,
    coerced: u64,
    durations: Vec<u64>,
}

#[derive(Default)]
struct ToolCount {
    attempts: u64,
    mistakes: u64,
}

/// What the audit log holds from `since` (a `YYYY-MM-DD` day, included) on.
#[derive(Default)]
struct Audit {
    days: BTreeMap<String, Day>,
    tools: BTreeMap<String, ToolCount>,
    first_day: Option<String>,
}

fn read_audit(hub_dir: &Path, since: Option<&str>) -> Audit {
    let mut audit = Audit::default();
    for file in crate::stats::audit_files(hub_dir) {
        let Ok(handle) = std::fs::File::open(&file) else {
            continue;
        };
        for text in BufReader::new(handle).lines().map_while(Result::ok) {
            let Ok(line) = serde_json::from_str::<Line>(&text) else {
                continue;
            };
            add_line(&mut audit, line, since);
        }
    }
    audit
}

fn add_line(audit: &mut Audit, line: Line, since: Option<&str>) {
    let Some(day) = line.ts.get(..10).filter(|day| crate::stats::is_day(day)) else {
        return;
    };
    if line.server.is_empty() {
        return;
    }
    if audit.first_day.as_deref().is_none_or(|first| day < first) {
        audit.first_day = Some(day.to_string());
    }
    if since.is_some_and(|since| day < since) {
        return;
    }
    // A call sent to the tool, whatever came back, or refused before it. A cache hit and a
    // call waiting for confirmation are not attempts of the agent.
    if !matches!(
        line.status.as_str(),
        "ok" | "error" | "tool_error" | "unknown_outcome" | "not_executed" | "deferred" | "blocked"
    ) {
        return;
    }
    let mistake = line.error.as_deref().and_then(mistake_of);
    let entry = audit.days.entry(day.to_string()).or_default();
    entry.attempts += 1;
    if let Some(mistake) = mistake {
        *entry.mistakes.entry(mistake.key()).or_default() += 1;
    }
    if line.renamed_arguments.is_some_and(|names| !names.is_empty()) {
        entry.renamed += 1;
    }
    if line.coerced_arguments.is_some_and(|names| !names.is_empty()) {
        entry.coerced += 1;
    }
    // A refused call took no time; a deferred one only says when it was put aside.
    if !matches!(line.status.as_str(), "blocked" | "deferred") {
        if let Some(ms) = line.duration_ms {
            entry.durations.push(ms);
        }
    }
    let tool = audit
        .tools
        .entry(format!("{}/{}", line.server, line.tool))
        .or_default();
    tool.attempts += 1;
    if mistake.is_some() {
        tool.mistakes += 1;
    }
}

/// The value under which `share` of the sorted durations fall (nearest rank).
fn percentile(sorted: &[u64], share: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((share * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

fn durations(mut values: Vec<u64>) -> Value {
    values.sort_unstable();
    let count = values.len() as u64;
    let average = values
        .iter()
        .sum::<u64>()
        .checked_div(count)
        .unwrap_or(0);
    json!({
        "count": count,
        "averageMs": average,
        "medianMs": percentile(&values, 0.5),
        "p95Ms": percentile(&values, 0.95),
    })
}

/// Searches per day from the client's file: how many, and the tokens their results put in the
/// context.
fn searches_by_day(hub_dir: &Path, since: Option<&str>) -> BTreeMap<String, (u64, u64)> {
    let client: Value = std::fs::read_to_string(hub_dir.join(crate::stats::CLIENT_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let mut days = BTreeMap::new();
    for (day, entry) in client
        .get("byDay")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if !crate::stats::is_day(day) || since.is_some_and(|since| day.as_str() < since) {
            continue;
        }
        let Some(searches) = entry.get("searches") else {
            continue;
        };
        let number = |key: &str| {
            searches
                .get(key)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n > 0.0)
                .unwrap_or(0.0)
                .round() as u64
        };
        days.insert(day.clone(), (number("count"), number("tokens")));
    }
    days
}

/// The Measures report from `since` (a `YYYY-MM-DD` day, included; `None` = all the audit log
/// holds): totals, one row per day, and the tools that drew the most mistakes.
pub fn report(hub_dir: &Path, since: Option<&str>) -> Value {
    let audit = read_audit(hub_dir, since);
    let searches = searches_by_day(hub_dir, since);

    let mut all_durations = Vec::new();
    let mut totals_mistakes: BTreeMap<&'static str, u64> = BTreeMap::new();
    let (mut attempts, mut renamed, mut coerced) = (0, 0, 0);
    let mut day_names: Vec<&String> = audit.days.keys().chain(searches.keys()).collect();
    day_names.sort();
    day_names.dedup();
    let days: Vec<Value> = day_names
        .into_iter()
        .map(|name| {
            let empty = Day::default();
            let day = audit.days.get(name).unwrap_or(&empty);
            let mistakes: u64 = day.mistakes.values().sum();
            attempts += day.attempts;
            renamed += day.renamed;
            coerced += day.coerced;
            for (key, n) in &day.mistakes {
                *totals_mistakes.entry(key).or_default() += n;
            }
            all_durations.extend_from_slice(&day.durations);
            let (search_count, search_tokens) = searches.get(name).copied().unwrap_or((0, 0));
            json!({
                "day": name,
                "attempts": day.attempts,
                "firstTry": day.attempts - mistakes,
                "mistakes": mistakes,
                "fixed": day.renamed + day.coerced,
                "durations": durations(day.durations.clone()),
                "searches": search_count,
                "searchTokens": search_tokens,
            })
        })
        .collect();
    let mistakes: u64 = totals_mistakes.values().sum();
    let (search_count, search_tokens) = searches
        .values()
        .fold((0, 0), |(c, t), (count, tokens)| (c + count, t + tokens));

    let mut tools: Vec<(&String, &ToolCount)> = audit
        .tools
        .iter()
        .filter(|(_, count)| count.mistakes > 0)
        .collect();
    tools.sort_by(|a, b| b.1.mistakes.cmp(&a.1.mistakes).then(a.0.cmp(b.0)));
    let tools: Vec<Value> = tools
        .into_iter()
        .take(TOP_TOOLS)
        .map(|(name, count)| {
            json!({"tool": name, "attempts": count.attempts, "mistakes": count.mistakes})
        })
        .collect();

    json!({
        "since": since,
        "auditSince": audit.first_day,
        "totals": {
            "attempts": attempts,
            "firstTry": attempts - mistakes,
            "mistakes": totals_mistakes,
            "renamed": renamed,
            "coerced": coerced,
            "durations": durations(all_durations),
            "searches": search_count,
            "searchTokens": search_tokens,
        },
        "days": days,
        "tools": tools,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mistakes_are_read_from_the_error_text() {
        let cases = [
            ("Unknown argument 'path' for depsonar/depsonar_check: nothing was executed.", Some(Mistake::Argument)),
            ("Unknown arguments 'from', 'to' for depsonar/depsonar_changelog", Some(Mistake::Argument)),
            ("MCP error -32602: Input validation error: Invalid arguments for tool fl_act", Some(Mistake::Format)),
            (r#"{"error":{"name":"ZodError","message":"[{\"code\":\"invalid_type\"}]"}}"#, Some(Mistake::Format)),
            ("Unknown tool 'add_memorie' on server 'MemoryPilot'", Some(Mistake::Tool)),
            ("Unknown server: github", Some(Mistake::Server)),
            ("Tool 'firecrawl_scrape' execution failed: Insufficient credits", None),
            ("Error: Tab t1 not found", None),
        ];
        for (text, expected) in cases {
            assert_eq!(mistake_of(text), expected, "{}", text);
        }
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let values: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile(&values, 0.5), 50);
        assert_eq!(percentile(&values, 0.95), 95);
        assert_eq!(percentile(&[7], 0.95), 7);
        assert_eq!(percentile(&[], 0.95), 0);
    }

    #[test]
    fn report_counts_first_tries_fixes_and_searches() {
        let dir = std::env::temp_dir().join(format!("mcphub-quality-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lines = [
            r#"{"ts":"2026-12-01T10:00:00Z","server":"db","tool":"read","status":"ok","duration_ms":100}"#,
            r#"{"ts":"2026-12-02T10:00:00Z","server":"db","tool":"read","status":"ok","duration_ms":100,"renamed_arguments":["path->project"]}"#,
            r#"{"ts":"2026-12-02T10:00:01Z","server":"db","tool":"read","status":"ok","duration_ms":300,"coerced_arguments":["limit"]}"#,
            r#"{"ts":"2026-12-02T10:00:02Z","server":"db","tool":"write","status":"blocked","duration_ms":0,"error":"Unknown argument 'x' for db/write"}"#,
            r#"{"ts":"2026-12-02T10:00:03Z","server":"db","tool":"write","status":"error","duration_ms":50,"error":"Input validation error"}"#,
            r#"{"ts":"2026-12-02T10:00:04Z","server":"db","tool":"write","status":"blocked","error":"refused by rule #2"}"#,
            r#"{"ts":"2026-12-02T10:00:05Z","server":"db","tool":"read","status":"cache_hit"}"#,
            r#"{"ts":"2026-12-02T10:00:06Z","server":"db","tool":"read","status":"tool_error","duration_ms":200,"error":"Invalid input: expected number"}"#,
            r#"{"ts":"2026-12-02T10:00:07Z","server":"db","tool":"read","status":"deferred","duration_ms":30000}"#,
            "not json",
        ];
        std::fs::write(dir.join("audit.jsonl"), lines.join("\n")).unwrap();
        std::fs::write(
            dir.join("client-usage-stats.json"),
            r#"{"byDay":{"2026-12-02":{"searches":{"count":4,"tokens":3000}},"bad":{"searches":{"count":9}}}}"#,
        )
        .unwrap();

        let report = report(&dir, Some("2026-12-02"));
        let totals = &report["totals"];
        assert_eq!(report["auditSince"], "2026-12-01");
        assert_eq!(totals["attempts"], 7);
        assert_eq!(totals["firstTry"], 4);
        assert_eq!(totals["mistakes"]["argument"], 1);
        assert_eq!(totals["mistakes"]["format"], 2);
        assert_eq!(totals["renamed"], 1);
        assert_eq!(totals["coerced"], 1);
        assert_eq!(totals["durations"]["count"], 4);
        assert_eq!(totals["durations"]["averageMs"], 162);
        assert_eq!(totals["searches"], 4);
        assert_eq!(totals["searchTokens"], 3000);
        assert_eq!(report["days"].as_array().unwrap().len(), 1);
        assert_eq!(report["tools"][0]["tool"], "db/write");
        assert_eq!(report["tools"][0]["mistakes"], 2);
        assert_eq!(report["tools"][1]["tool"], "db/read");
        assert_eq!(report["tools"][1]["mistakes"], 1);

        let everything = super::report(&dir, None);
        assert_eq!(everything["totals"]["attempts"], 8);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
