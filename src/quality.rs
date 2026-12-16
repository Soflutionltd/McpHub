//! Call quality for the Measures tab of the dashboard: how often an agent's call works the
//! first time, the mistakes that cost it a round trip, the ones McpHub fixed for it, how long
//! calls take, and what searches put in the context. Also the Failures tab: the calls that
//! were well formed but failed on the server's side, grouped by server and cause.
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

/// Failure groups listed, at most; the report says how many it leaves out.
const TOP_FAILURES: usize = 15;

/// Characters of an error message that name its cause, once numbers and ids are masked.
const CAUSE_CHARS: usize = 80;

/// Characters of the example message shown for a failure group.
const EXAMPLE_CHARS: usize = 200;

/// The cause given to failures logged before McpHub kept the tool's error message.
const NO_MESSAGE: &str = "(no message logged)";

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

/// How a well-formed call failed.
fn failure_kind(status: &str, error: &str) -> Option<&'static str> {
    let lower = error.to_lowercase();
    let timed_out = ["timeout", "timed out", "did not respond", "délai"]
        .iter()
        .any(|needle| lower.contains(needle));
    match status {
        "unknown_outcome" | "not_executed" => Some("timeout"),
        "error" if timed_out => Some("timeout"),
        "error" => Some("connection"),
        "tool_error" if timed_out => Some("timeout"),
        "tool_error" => Some("tool"),
        _ => None,
    }
}

/// What an error message says once the parts that change from one call to the next (numbers,
/// ids, quoted values) are masked: two failures with the same cause give the same text.
pub fn cause_of(error: &str) -> String {
    let mut cause = String::new();
    for word in error.split_whitespace() {
        let masked = if word.chars().any(|c| c.is_ascii_digit()) {
            let kept: String = word
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        '#'
                    } else {
                        c
                    }
                })
                .collect();
            // `#` runs collapse: an id and a number read the same.
            let mut collapsed = String::new();
            for c in kept.chars() {
                if !(c == '#' && collapsed.ends_with('#')) {
                    collapsed.push(c);
                }
            }
            collapsed
        } else {
            word.to_string()
        };
        if !cause.is_empty() {
            cause.push(' ');
        }
        cause.push_str(&masked);
        if cause.chars().count() >= CAUSE_CHARS {
            break;
        }
    }
    cause.chars().take(CAUSE_CHARS).collect()
}

#[derive(Default)]
struct FailureGroup {
    kind: &'static str,
    count: u64,
    last: String,
    tools: std::collections::BTreeSet<String>,
    example: String,
}

// Only accept fixed counters from traces. No arguments or diagnostics are exported here.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Sample {
    session: String,
    call_id: String,
    parent_id: Option<String>,
    elapsed_ms: u64,
    started_ms: u64,
    phases: BTreeMap<String, u64>,
}
pub fn valid_trace(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
#[derive(Default)]
struct Conversation {
    calls: BTreeMap<String, (Sample, bool, bool)>,
}
impl Conversation {
    fn summary(&self, id: &str) -> Value {
        let mut groups = BTreeMap::<&str, bool>::new();
        let mut spans = Vec::new();
        let mut samples = Vec::new();
        let mut children = 0;
        let mut phases = BTreeMap::<&str, u64>::new();
        let parents = self
            .calls
            .values()
            .filter_map(|(t, _, _)| t.parent_id.as_deref())
            .collect::<std::collections::BTreeSet<_>>();
        for (sample, ok, corrected) in self.calls.values() {
            let group = sample.parent_id.as_deref().unwrap_or(&sample.call_id);
            *groups.entry(group).or_insert(true) &= *ok && !*corrected;
            children += usize::from(sample.parent_id.is_some());
            if parents.contains(sample.call_id.as_str()) {
                continue;
            }
            let elapsed = sample.elapsed_ms.min(86_400_000);
            samples.push(elapsed);
            spans.push((sample.started_ms, sample.started_ms.saturating_add(elapsed)));
            for key in [
                "queue_ms",
                "policy_ms",
                "startup_ms",
                "exchange_ms",
                "human_ms",
                "prepare_ms",
            ] {
                *phases.entry(key).or_default() += sample
                    .phases
                    .get(key)
                    .copied()
                    .unwrap_or_default()
                    .min(elapsed);
            }
        }
        spans.sort_unstable();
        let (mut end, mut covered) = (0, 0u64);
        for (from, to) in spans {
            covered = covered.saturating_add(to.saturating_sub(end.max(from)));
            end = end.max(to);
        }
        json!({"id":id,"requests":groups.len(),"firstTry":groups.values().filter(|ok|**ok).count(),
        "children":children,"durations":durations(samples),"coveredMs":covered,"phases":phases})
    }
}

#[derive(Deserialize)]
struct Line {
    #[serde(default)]
    trace: Option<Sample>,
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
    corrected: bool,
    #[serde(default)]
    renamed_arguments: Option<Vec<String>>,
    #[serde(default)]
    coerced_arguments: Option<Vec<String>>,
}

#[derive(Default)]
struct Day {
    attempts: u64,
    failures: u64,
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
    conversations: BTreeMap<String, Conversation>,
    days: BTreeMap<String, Day>,
    tools: BTreeMap<String, ToolCount>,
    /// Keyed by server, kind and cause: the same cause can come back as two kinds (a failure
    /// logged without its message, for one).
    failures: BTreeMap<(String, &'static str, String), FailureGroup>,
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

fn add_line(audit: &mut Audit, mut line: Line, since: Option<&str>) {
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
    if matches!(
        line.status.as_str(),
        "ok" | "cache_hit"
            | "blocked"
            | "tool_error"
            | "unknown_outcome"
            | "error"
            | "not_executed"
    ) {
        if let Some(trace) = line.trace.take().filter(|t| {
            valid_trace(&t.session)
                && valid_trace(&t.call_id)
                && t.parent_id.as_deref().is_none_or(valid_trace)
        }) {
            let corrected = line.corrected
                || line
                    .renamed_arguments
                    .as_ref()
                    .is_some_and(|v| !v.is_empty())
                || line
                    .coerced_arguments
                    .as_ref()
                    .is_some_and(|v| !v.is_empty());
            audit
                .conversations
                .entry(trace.session.clone())
                .or_default()
                .calls
                .insert(
                    trace.call_id.clone(),
                    (
                        trace,
                        matches!(line.status.as_str(), "ok" | "cache_hit"),
                        corrected,
                    ),
                );
        }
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
    if line
        .renamed_arguments
        .is_some_and(|names| !names.is_empty())
    {
        entry.renamed += 1;
    }
    if line
        .coerced_arguments
        .is_some_and(|names| !names.is_empty())
    {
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
        return;
    }
    // A well-formed call that failed on the server's side. The message is already redacted
    // by the audit logger.
    let message = line.error.as_deref().map(str::trim).unwrap_or("");
    let Some(kind) = failure_kind(&line.status, message) else {
        return;
    };
    entry.failures += 1;
    let cause = if message.is_empty() {
        NO_MESSAGE.to_string()
    } else {
        cause_of(message)
    };
    let group = audit
        .failures
        .entry((line.server.clone(), kind, cause))
        .or_default();
    group.kind = kind;
    group.count += 1;
    group.tools.insert(line.tool.clone());
    if line.ts >= group.last {
        group.last = line.ts.clone();
        group.example = message.chars().take(EXAMPLE_CHARS).collect();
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
    let average = values.iter().sum::<u64>().checked_div(count).unwrap_or(0);
    json!({
        "count": count,
        "averageMs": average,
        "medianMs": percentile(&values, 0.5),
        "p95Ms": percentile(&values, 0.95),
    })
}

/// Searches per day from the client's file: how many, and the tokens their results put in the
/// context.
fn searches_by_day(
    context: &mut BTreeMap<String, BTreeMap<String, u64>>,
    hub_dir: &Path,
    since: Option<&str>,
) -> BTreeMap<String, (u64, u64)> {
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
        for (app, events) in entry
            .get("context")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let dest = context.entry(app.clone()).or_default();
            for (event, n) in events.as_object().into_iter().flatten() {
                let x = dest.entry(event.clone()).or_default();
                *x = x.saturating_add(n.as_u64().unwrap_or_default());
            }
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

pub fn conversation_report(dir: &Path, since: Option<&str>, id: &str) -> Value {
    read_audit(dir, since)
        .conversations
        .get(id)
        .map(|c| c.summary(id))
        .unwrap_or(Value::Null)
}

/// The Measures report from `since` (a `YYYY-MM-DD` day, included; `None` = all the audit log
/// holds): totals, one row per day, and the tools that drew the most mistakes.
pub fn report(hub_dir: &Path, since: Option<&str>) -> Value {
    let audit = read_audit(hub_dir, since);
    let mut context = BTreeMap::new();
    let searches = searches_by_day(&mut context, hub_dir, since);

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
                "failures": day.failures,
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
        "context":context,"auditSince": audit.first_day,
        "conversations":audit.conversations.iter().map(|(id,c)|c.summary(id)).collect::<Vec<_>>(),
        "failures": failures_report(&audit.failures),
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

/// Failures per kind and per server, and the most frequent groups (server and cause).
fn failures_report(groups: &BTreeMap<(String, &'static str, String), FailureGroup>) -> Value {
    let mut kinds: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut servers: BTreeMap<&str, u64> = BTreeMap::new();
    for ((server, _, _), group) in groups {
        *kinds.entry(group.kind).or_default() += group.count;
        *servers.entry(server.as_str()).or_default() += group.count;
    }
    let mut servers: Vec<(&str, u64)> = servers.into_iter().collect();
    servers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let mut sorted: Vec<(&(String, &'static str, String), &FailureGroup)> = groups.iter().collect();
    sorted.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(b.1.last.cmp(&a.1.last)));
    let listed: Vec<Value> = sorted
        .iter()
        .take(TOP_FAILURES)
        .map(|((server, _, cause), group)| {
            json!({
                "server": server,
                "kind": group.kind,
                "cause": cause,
                "count": group.count,
                "last": group.last,
                "tools": group.tools,
                "example": group.example,
            })
        })
        .collect();
    json!({
        "total": kinds.values().sum::<u64>(),
        "kinds": kinds,
        "servers": servers
            .into_iter()
            .map(|(server, count)| json!({"server": server, "count": count}))
            .collect::<Vec<_>>(),
        "groups": listed,
        "hiddenGroups": sorted.len().saturating_sub(TOP_FAILURES),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mistakes_are_read_from_the_error_text() {
        let cases = [
            (
                "Unknown argument 'path' for depsonar/depsonar_check: nothing was executed.",
                Some(Mistake::Argument),
            ),
            (
                "Unknown arguments 'from', 'to' for depsonar/depsonar_changelog",
                Some(Mistake::Argument),
            ),
            (
                "MCP error -32602: Input validation error: Invalid arguments for tool fl_act",
                Some(Mistake::Format),
            ),
            (
                r#"{"error":{"name":"ZodError","message":"[{\"code\":\"invalid_type\"}]"}}"#,
                Some(Mistake::Format),
            ),
            (
                "Unknown tool 'add_memorie' on server 'MemoryPilot'",
                Some(Mistake::Tool),
            ),
            ("Unknown server: github", Some(Mistake::Server)),
            (
                "Tool 'firecrawl_scrape' execution failed: Insufficient credits",
                None,
            ),
            ("Error: Tab t1 not found", None),
        ];
        for (text, expected) in cases {
            assert_eq!(mistake_of(text), expected, "{}", text);
        }
    }

    #[test]
    fn conversation_filter_combines_rotated_logs_without_repeating_parallel_or_script_time() {
        let dir = std::env::temp_dir().join(format!("mcphub-trace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = "a".repeat(32);
        let sample = |id: &str, parent: Option<&str>, elapsed: u64, status: &str| {
            json!({
          "server":"docs","tool":"get_status","status":status,"ts":"2026-12-02T00:00:00Z",
          "error":"private text","trace":{"session":session,"call_id":id.repeat(32),"parent_id":parent.map(|s|s.repeat(32)),
            "elapsed_ms":elapsed,"phases":{"exchange_ms":elapsed,"secret":5}}
        }).to_string()
        };
        std::fs::write(
            dir.join("audit.jsonl"),
            [
                sample("b", None, 99, "ok"),
                sample("d", Some("b"), 7, "tool_error"),
                sample("d", Some("b"), 3, "deferred"),
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(dir.join("audit.1.jsonl"), sample("c", Some("b"), 5, "ok")).unwrap();
        let report = conversation_report(&dir, None, &session);
        assert_eq!(report["requests"], 1);
        assert_eq!(report["children"], 2);
        assert_eq!(report["firstTry"], 0);
        assert_eq!(report["coveredMs"], 7);
        assert_eq!(report["durations"]["p95Ms"], 7);
        assert_eq!(report["phases"]["exchange_ms"], 12);
        assert!(!report.to_string().contains("secret") && !report.to_string().contains("private"));
        assert!(conversation_report(&dir, None, &"f".repeat(32)).is_null());
        std::fs::remove_dir_all(dir).unwrap();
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

        // The tool error here is a format mistake: a mistake, not a failure.
        assert_eq!(report["failures"]["total"], 0);
        assert_eq!(report["days"][0]["failures"], 0);

        let everything = super::report(&dir, None);
        assert_eq!(everything["totals"]["attempts"], 8);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn causes_mask_what_changes_between_calls() {
        assert_eq!(
            cause_of("Error: Tab t12 not found: closed, released after 30 min"),
            cause_of("Error: Tab t7 not found: closed, released after 5 min")
        );
        assert_eq!(
            cause_of("MCP error: HTTP 403 Forbidden de stripe"),
            "MCP error: HTTP # Forbidden de stripe"
        );
        assert_ne!(
            cause_of("HTTP 403 Forbidden"),
            cause_of("HTTP 422 Unprocessable Entity")
        );
        assert!(cause_of(&"word ".repeat(100)).chars().count() <= CAUSE_CHARS);
    }

    #[test]
    fn failures_leave_out_mistakes_and_refusals() {
        let dir = std::env::temp_dir().join(format!("mcphub-failures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lines = [
            r#"{"ts":"2026-12-03T10:00:00Z","server":"deps","tool":"audit","status":"unknown_outcome","error":"[issue inconnue] deps/audit : transmise"}"#,
            r#"{"ts":"2026-12-03T10:00:01Z","server":"deps","tool":"check","status":"not_executed","error":"[non transmis] Timeout after 60s"}"#,
            r#"{"ts":"2026-12-03T10:00:02Z","server":"web","tool":"open","status":"tool_error","error":"Error: Tab t1 not found"}"#,
            r#"{"ts":"2026-12-03T10:00:03Z","server":"web","tool":"act","status":"tool_error","error":"Error: Tab t22 not found"}"#,
            r#"{"ts":"2026-12-03T10:00:04Z","server":"db","tool":"sql","status":"tool_error"}"#,
            r#"{"ts":"2026-12-03T10:00:04Z","server":"db","tool":"sql","status":"unknown_outcome"}"#,
            r#"{"ts":"2026-12-03T10:00:05Z","server":"pay","tool":"refund","status":"error","error":"HTTP 403 Forbidden"}"#,
            r#"{"ts":"2026-12-03T10:00:06Z","server":"pay","tool":"refund","status":"error","error":"Server did not respond within 30s"}"#,
            r#"{"ts":"2026-12-03T10:00:07Z","server":"web","tool":"act","status":"tool_error","error":"Input validation error: bad"}"#,
            r#"{"ts":"2026-12-03T10:00:08Z","server":"db","tool":"drop","status":"blocked","error":"refused by rule #2"}"#,
            r#"{"ts":"2026-12-03T10:00:09Z","server":"db","tool":"sql","status":"ok"}"#,
        ];
        std::fs::write(dir.join("audit.jsonl"), lines.join("\n")).unwrap();
        let failures = report(&dir, None)["failures"].clone();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(failures["total"], 8);
        assert_eq!(failures["kinds"]["timeout"], 4);
        assert_eq!(failures["kinds"]["tool"], 3);
        assert_eq!(failures["kinds"]["connection"], 1);
        // Two servers with two failures each: the tie goes by name.
        assert_eq!(failures["servers"][0], json!({"server": "db", "count": 2}));
        assert_eq!(
            failures["servers"][1],
            json!({"server": "deps", "count": 2})
        );
        assert_eq!(failures["hiddenGroups"], 0);
        let groups = failures["groups"].as_array().unwrap();
        let tabs = groups.iter().find(|g| g["server"] == "web").unwrap();
        assert_eq!(tabs["count"], 2);
        assert_eq!(tabs["tools"], json!(["act", "open"]));
        assert_eq!(tabs["example"], "Error: Tab t22 not found");
        // Two failures without a message, of two kinds: two groups, each counted in its kind.
        let silent: Vec<&Value> = groups.iter().filter(|g| g["server"] == "db").collect();
        assert_eq!(silent.len(), 2);
        assert!(silent
            .iter()
            .all(|g| g["cause"] == NO_MESSAGE && g["count"] == 1));
    }
}
