//! Shared usage statistics (`client-usage-stats.json`) and honest `mcphub_savings` calculation.
//!
//! Direct port of `client/index.js` lines 192-360, 570-675, and 2890-3055.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::tokens::result_tokens;

const USAGE_COUNTERS: &[&str] = &[
    "calls",
    "searches",
    "batches",
    "bootstrapCalls",
    "suggestionsServed",
    "runs",
    "runCalls",
    "childResultBytes",
];

const USAGE_DAYS_KEPT: usize = 400;
const SESSIONS_PER_DAY_KEPT: usize = 500;
const USAGE_LOCK_WAIT_MS: u64 = 2_000;
const USAGE_LOCK_STALE_MS: u64 = 5_000;
pub const CURSOR_CATALOG_DESCRIPTION_LIMIT: usize = 200;
pub const RUN_USAGE_KEY: &str = "mcphub_run";

#[derive(Debug, Clone, Copy, Default)]
pub struct HubCatalogSize {
    pub full_bytes: usize,
    pub name_bytes: usize,
    pub routing_bytes: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ServerUsageDelta {
    pub calls: u64,
    pub result_bytes: u64,
    pub raw_bytes: u64,
    pub measured_bytes: u64,
    pub tokens: f64,
    pub token_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct DayServerUsage {
    pub calls: u64,
    pub tokens: f64,
    pub raw_tokens: f64,
}

#[derive(Debug, Clone, Default)]
pub struct DaySearches {
    pub count: u64,
    pub tokens: f64,
}

#[derive(Debug, Clone, Default)]
pub struct DayUsage {
    pub conversations: u64,
    pub sessions: BTreeMap<String, Vec<String>>,
    pub hub_catalog: Option<HubCatalogSize>,
    pub searches: Option<DaySearches>,
    pub servers: BTreeMap<String, DayServerUsage>,
}

#[derive(Debug, Clone, Default)]
pub struct UsageDelta {
    pub calls: u64,
    pub searches: u64,
    pub batches: u64,
    pub bootstrap_calls: u64,
    pub suggestions_served: u64,
    pub runs: u64,
    pub run_calls: u64,
    pub child_result_bytes: u64,
    pub by_server: BTreeMap<String, ServerUsageDelta>,
    pub by_day: BTreeMap<String, DayUsage>,
}

impl UsageDelta {
    pub fn is_empty(&self) -> bool {
        self.calls == 0
            && self.searches == 0
            && self.batches == 0
            && self.bootstrap_calls == 0
            && self.suggestions_served == 0
            && self.runs == 0
            && self.run_calls == 0
            && self.child_result_bytes == 0
            && self.by_server.is_empty()
            && self.by_day.is_empty()
    }

    pub fn merge_from(&mut self, other: &UsageDelta) {
        self.calls += other.calls;
        self.searches += other.searches;
        self.batches += other.batches;
        self.bootstrap_calls += other.bootstrap_calls;
        self.suggestions_served += other.suggestions_served;
        self.runs += other.runs;
        self.run_calls += other.run_calls;
        self.child_result_bytes += other.child_result_bytes;

        for (server, entry) in &other.by_server {
            let total = self.by_server.entry(server.clone()).or_default();
            total.calls += entry.calls;
            total.result_bytes += entry.result_bytes;
            total.raw_bytes += entry.raw_bytes;
            total.measured_bytes += entry.measured_bytes;
            total.tokens += entry.tokens;
            total.token_bytes += entry.token_bytes;
        }

        for (day, added_day) in &other.by_day {
            if !is_iso_day(day) {
                continue;
            }
            let total = self.by_day.entry(day.clone()).or_default();
            total.conversations += added_day.conversations;
            let mut session_count = total.sessions.len();
            for (session, servers) in &added_day.sessions {
                if !total.sessions.contains_key(session) {
                    if session_count >= SESSIONS_PER_DAY_KEPT {
                        continue;
                    }
                    session_count += 1;
                }
                let kept = total.sessions.entry(session.clone()).or_default();
                for server in servers {
                    if !kept.contains(server) {
                        kept.push(server.clone());
                    }
                }
            }
            if let Some(hub) = added_day.hub_catalog {
                total.hub_catalog = Some(hub);
            }
            if let Some(added_searches) = &added_day.searches {
                let target_searches = total.searches.get_or_insert_with(DaySearches::default);
                target_searches.count += added_searches.count;
                target_searches.tokens += added_searches.tokens;
            }
            for (server, entry) in &added_day.servers {
                let sum = total.servers.entry(server.clone()).or_default();
                sum.calls += entry.calls;
                sum.tokens += entry.tokens;
                sum.raw_tokens += entry.raw_tokens;
            }
        }
    }

    pub fn from_json(value: &Value) -> Self {
        let mut out = Self {
            calls: count_u64(value.get("calls")),
            searches: count_u64(value.get("searches")),
            batches: count_u64(value.get("batches")),
            bootstrap_calls: count_u64(value.get("bootstrapCalls")),
            suggestions_served: count_u64(value.get("suggestionsServed")),
            runs: count_u64(value.get("runs")),
            run_calls: count_u64(value.get("runCalls")),
            child_result_bytes: count_u64(value.get("childResultBytes")),
            by_server: BTreeMap::new(),
            by_day: BTreeMap::new(),
        };
        if let Some(servers) = value.get("byServer").and_then(Value::as_object) {
            for (server, entry) in servers {
                out.by_server.insert(
                    server.clone(),
                    ServerUsageDelta {
                        calls: count_u64(entry.get("calls")),
                        result_bytes: count_u64(entry.get("resultBytes")),
                        raw_bytes: count_u64(entry.get("rawBytes")),
                        measured_bytes: count_u64(entry.get("measuredBytes")),
                        tokens: count_f64(entry.get("tokens")),
                        token_bytes: count_u64(entry.get("tokenBytes")),
                    },
                );
            }
        }
        if let Some(days) = value.get("byDay").and_then(Value::as_object) {
            for (day, entry) in days {
                if !is_iso_day(day) {
                    continue;
                }
                let mut d = DayUsage {
                    conversations: count_u64(entry.get("conversations")),
                    ..Default::default()
                };
                if let Some(sessions) = entry.get("sessions").and_then(Value::as_object) {
                    for (sid, list) in sessions {
                        if let Some(arr) = list.as_array() {
                            let names: Vec<String> = arr
                                .iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect();
                            d.sessions.insert(sid.clone(), names);
                        }
                    }
                }
                if let Some(hub) = entry.get("hubCatalog").and_then(Value::as_object) {
                    if let (Some(full), Some(name), Some(routing)) = (
                        hub.get("fullBytes").and_then(Value::as_u64),
                        hub.get("nameBytes").and_then(Value::as_u64),
                        hub.get("routingBytes").and_then(Value::as_u64),
                    ) {
                        d.hub_catalog = Some(HubCatalogSize {
                            full_bytes: full as usize,
                            name_bytes: name as usize,
                            routing_bytes: routing as usize,
                        });
                    }
                }
                if let Some(searches) = entry.get("searches").and_then(Value::as_object) {
                    d.searches = Some(DaySearches {
                        count: count_u64(searches.get("count")),
                        tokens: count_f64(searches.get("tokens")),
                    });
                }
                if let Some(servers) = entry.get("servers").and_then(Value::as_object) {
                    for (srv, se) in servers {
                        d.servers.insert(
                            srv.clone(),
                            DayServerUsage {
                                calls: count_u64(se.get("calls")),
                                tokens: count_f64(se.get("tokens")),
                                raw_tokens: count_f64(se.get("rawTokens")),
                            },
                        );
                    }
                }
                out.by_day.insert(day.clone(), d);
            }
        }
        out
    }

    pub fn to_json(&self, started_at: &str) -> Value {
        let mut by_server = Map::new();
        for (server, e) in &self.by_server {
            by_server.insert(
                server.clone(),
                json!({
                    "calls": e.calls,
                    "resultBytes": e.result_bytes,
                    "rawBytes": e.raw_bytes,
                    "measuredBytes": e.measured_bytes,
                    "tokens": e.tokens,
                    "tokenBytes": e.token_bytes,
                }),
            );
        }
        let mut by_day = Map::new();
        for (day, d) in &self.by_day {
            let mut obj = Map::new();
            obj.insert("conversations".to_string(), json!(d.conversations));
            if !d.sessions.is_empty() {
                obj.insert("sessions".to_string(), json!(d.sessions));
            }
            if let Some(hub) = d.hub_catalog {
                obj.insert(
                    "hubCatalog".to_string(),
                    json!({
                        "fullBytes": hub.full_bytes,
                        "nameBytes": hub.name_bytes,
                        "routingBytes": hub.routing_bytes,
                    }),
                );
            }
            if let Some(searches) = &d.searches {
                obj.insert(
                    "searches".to_string(),
                    json!({
                        "count": searches.count,
                        "tokens": searches.tokens,
                    }),
                );
            }
            let mut srv_map = Map::new();
            for (srv, se) in &d.servers {
                srv_map.insert(
                    srv.clone(),
                    json!({
                        "calls": se.calls,
                        "tokens": se.tokens,
                        "rawTokens": se.raw_tokens,
                    }),
                );
            }
            obj.insert("servers".to_string(), Value::Object(srv_map));
            by_day.insert(day.clone(), Value::Object(obj));
        }

        let mut root = Map::new();
        for &counter in USAGE_COUNTERS {
            let val = match counter {
                "calls" => self.calls,
                "searches" => self.searches,
                "batches" => self.batches,
                "bootstrapCalls" => self.bootstrap_calls,
                "suggestionsServed" => self.suggestions_served,
                "runs" => self.runs,
                "runCalls" => self.run_calls,
                "childResultBytes" => self.child_result_bytes,
                _ => 0,
            };
            root.insert(counter.to_string(), json!(val));
        }
        root.insert("byServer".to_string(), Value::Object(by_server));
        root.insert("byDay".to_string(), Value::Object(by_day));
        root.insert(
            "startedAt".to_string(),
            Value::String(started_at.to_string()),
        );
        Value::Object(root)
    }

    pub fn prune_days(&mut self) {
        while self.by_day.len() > USAGE_DAYS_KEPT {
            if let Some(oldest) = self.by_day.keys().next().cloned() {
                self.by_day.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

/// Manages in-process usage counters and locked atomic merges into `client-usage-stats.json`.
#[derive(Debug)]
pub struct UsageTracker {
    usage_path: PathBuf,
    lock_path: PathBuf,
    session_id: String,
    hub_catalog: Option<HubCatalogSize>,
    pending: UsageDelta,
}

impl UsageTracker {
    pub fn new(usage_path: PathBuf, session_id: String) -> Self {
        let mut lock_os = usage_path.as_os_str().to_os_string();
        lock_os.push(".lock");
        Self {
            usage_path,
            lock_path: PathBuf::from(lock_os),
            session_id,
            hub_catalog: None,
            pending: UsageDelta::default(),
        }
    }

    pub fn set_hub_catalog(&mut self, catalog: HubCatalogSize) {
        self.hub_catalog = Some(catalog);
    }

    pub fn record_child_result_bytes(&mut self, bytes: u64) {
        self.pending.child_result_bytes += bytes;
    }

    pub fn record_call_count(&mut self, count: u64) {
        self.pending.calls += count;
    }

    pub fn record_batch(&mut self, calls_in_batch: u64) {
        self.pending.batches += 1;
        self.pending.calls += calls_in_batch;
    }

    pub fn record_run(&mut self) {
        self.pending.runs += 1;
    }

    pub fn record_run_calls(&mut self, count: u64) {
        self.pending.run_calls += count;
    }

    pub fn record_search_count(&mut self) {
        self.pending.searches += 1;
    }

    pub fn record_suggestion_served(&mut self) {
        self.pending.suggestions_served += 1;
    }

    pub fn record_bootstrap_conversation(&mut self) {
        self.pending.bootstrap_calls += 1;
        let day = today_utc();
        let entry = self.pending.by_day.entry(day).or_default();
        entry.conversations += 1;
        if let Some(cat) = self.hub_catalog {
            entry.hub_catalog = Some(cat);
        }
    }

    pub fn record_search_usage(&mut self, result: &Value) {
        let day = today_utc();
        let entry = self.pending.by_day.entry(day).or_default();
        let searches = entry.searches.get_or_insert_with(DaySearches::default);
        searches.count += 1;
        searches.tokens += result_tokens(Some(result));
    }

    pub fn record_day_usage(&mut self, server: &str, tokens: f64, raw_tokens: f64) {
        let day = today_utc();
        let entry = self.pending.by_day.entry(day).or_default();
        let srv = entry.servers.entry(server.to_string()).or_default();
        srv.calls += 1;
        srv.tokens += tokens;
        srv.raw_tokens += raw_tokens;
        if server != RUN_USAGE_KEY {
            let sid = self.session_id.clone();
            if entry.sessions.contains_key(&sid) || entry.sessions.len() < SESSIONS_PER_DAY_KEPT {
                let list = entry.sessions.entry(sid).or_default();
                if !list.iter().any(|s| s == server) {
                    list.push(server.to_string());
                }
            }
        }
        if let Some(cat) = self.hub_catalog {
            entry.hub_catalog = Some(cat);
        }
    }

    pub fn record_run_usage(
        &mut self,
        delivered_bytes: u64,
        raw_bytes: u64,
        delivered_tokens: f64,
        raw_tokens: f64,
    ) {
        let effective_raw_bytes = raw_bytes.max(delivered_bytes);
        let effective_raw_tokens = raw_tokens.max(delivered_tokens);
        let entry = self
            .pending
            .by_server
            .entry(RUN_USAGE_KEY.to_string())
            .or_default();
        entry.calls += 1;
        entry.result_bytes += delivered_bytes;
        entry.tokens += delivered_tokens;
        entry.token_bytes += delivered_bytes;
        entry.raw_bytes += effective_raw_bytes;
        entry.measured_bytes += delivered_bytes;

        self.record_day_usage(RUN_USAGE_KEY, delivered_tokens, effective_raw_tokens);
    }

    pub fn record_server_usage(&mut self, server: &str, raw: &Value, delivered: &Value) {
        let raw_is_err = raw.get("isError").and_then(Value::as_bool) == Some(true);
        if raw_is_err
            && super::suggestions::is_unknown_server_text(&super::shaping::extract_text(raw))
        {
            return;
        }
        let delivered_bytes = serde_json::to_string(delivered)
            .map(|s| s.len() as u64)
            .unwrap_or(0);
        let raw_bytes = serde_json::to_string(raw)
            .map(|s| s.len() as u64)
            .unwrap_or(0);
        let delivered_tokens = result_tokens(Some(delivered));
        let raw_tokens = delivered_tokens.max(result_tokens(Some(raw)));

        let entry = self
            .pending
            .by_server
            .entry(server.to_string())
            .or_default();
        entry.calls += 1;
        entry.result_bytes += delivered_bytes;
        entry.tokens += delivered_tokens;
        entry.token_bytes += delivered_bytes;
        entry.raw_bytes += raw_bytes;
        entry.measured_bytes += delivered_bytes;

        self.record_day_usage(server, delivered_tokens, raw_tokens);
    }

    /// Atomically merges pending counters into `client-usage-stats.json` under a stale-safe lock.
    /// Never fails a tool call: on I/O failure, counters remain queued for the next flush.
    pub fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let counted = std::mem::take(&mut self.pending);
        let write_result = with_usage_lock(&self.lock_path, || {
            let (mut totals, started_at) = read_usage_file(&self.usage_path);
            totals.merge_from(&counted);
            totals.prune_days();
            let payload = totals.to_json(&started_at);
            crate::config::write_raw_atomic(&self.usage_path, &payload)
        });
        if write_result.is_err() {
            self.pending.merge_from(&counted);
        }
    }

    /// Flushes and returns the combined usage totals across all windows plus pending delta.
    pub fn read_shared_totals(&mut self) -> (UsageDelta, String) {
        self.flush();
        let (mut totals, started_at) = read_usage_file(&self.usage_path);
        totals.merge_from(&self.pending);
        (totals, started_at)
    }

    /// Reads per-server call counts from `client-usage-stats.json` (used for routing table order).
    pub fn read_calls_by_server(&self) -> HashMap<String, u64> {
        let (totals, _) = read_usage_file(&self.usage_path);
        let mut counts: HashMap<String, u64> = HashMap::new();
        for (server, entry) in totals.by_server {
            let key = super::projects::server_key(&server);
            *counts.entry(key).or_insert(0) += entry.calls;
        }
        counts
    }
}

pub fn read_usage_file(path: &Path) -> (UsageDelta, String) {
    let fallback_started = now_iso_utc();
    let Ok(text) = std::fs::read_to_string(path) else {
        return (UsageDelta::default(), fallback_started);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (UsageDelta::default(), fallback_started);
    };
    let started = value
        .get("startedAt")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or(fallback_started);
    (UsageDelta::from_json(&value), started)
}

fn with_usage_lock<T>(
    lock_path: &Path,
    task: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(USAGE_LOCK_WAIT_MS);
    loop {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(lock_path) {
            Ok(_file) => break,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = std::fs::metadata(lock_path) {
                    if let Ok(modified) = meta.modified() {
                        if modified.elapsed().unwrap_or_default()
                            > Duration::from_millis(USAGE_LOCK_STALE_MS)
                        {
                            let _ = std::fs::remove_file(lock_path);
                            continue;
                        }
                    }
                }
                if std::time::Instant::now() >= deadline {
                    return Err("client-usage-stats.json is locked by another window".to_string());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    let outcome = task();
    let _ = std::fs::remove_file(lock_path);
    outcome
}

pub fn approximate_tokens(result_bytes: u64, tokens: f64, token_bytes: u64) -> u64 {
    let extra = result_bytes.saturating_sub(token_bytes) as f64 / 4.0;
    (tokens.max(0.0) + extra).round() as u64
}

pub fn shaping_savings(raw_bytes: u64, delivered_bytes: u64) -> Map<String, Value> {
    let mut map = Map::new();
    if raw_bytes == 0 {
        return map;
    }
    let saved_bytes = raw_bytes.saturating_sub(delivered_bytes);
    let saved_percent = ((saved_bytes as f64 / raw_bytes as f64) * 1000.0).round() / 10.0;
    map.insert("rawBytes".to_string(), json!(raw_bytes));
    map.insert("savedBytes".to_string(), json!(saved_bytes));
    map.insert("savedPercent".to_string(), json!(saved_percent));
    map.insert(
        "approximateTokensSaved".to_string(),
        json!((saved_bytes as f64 / 4.0).round() as u64),
    );
    map
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SchemaCatalogMetrics {
    pub server_count: usize,
    pub tool_count: usize,
    pub full_schema_bytes: usize,
    pub cursor_catalog_bytes: usize,
    pub claude_code_name_bytes: usize,
}

fn count_u64(val: Option<&Value>) -> u64 {
    val.and_then(|v| {
        v.as_u64().or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| f as u64)
        })
    })
    .unwrap_or(0)
}

fn count_f64(val: Option<&Value>) -> f64 {
    val.and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(0.0)
}

fn is_iso_day(day: &str) -> bool {
    let bytes = day.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

/// Current UTC calendar date (`YYYY-MM-DD`) using Howard Hinnant's civil-from-days algorithm.
pub fn today_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn now_iso_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_tracker_flushes_and_merges_across_windows() {
        let tmp = std::env::temp_dir().join(format!("mcphub-usage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("client-usage-stats.json");

        let mut win1 = UsageTracker::new(path.clone(), "s1".to_string());
        win1.set_hub_catalog(HubCatalogSize {
            full_bytes: 1000,
            name_bytes: 120,
            routing_bytes: 400,
        });
        win1.record_call_count(1);
        win1.record_server_usage(
            "supabase",
            &json!({ "content": [{ "type": "text", "text": "x".repeat(400) }] }),
            &json!({ "content": [{ "type": "text", "text": "x".repeat(100) }] }),
        );
        win1.flush();

        let mut win2 = UsageTracker::new(path.clone(), "s2".to_string());
        win2.record_call_count(2);
        win2.record_bootstrap_conversation();
        let (totals, started) = win2.read_shared_totals();
        assert!(!started.is_empty());
        assert_eq!(totals.calls, 3);
        assert_eq!(totals.bootstrap_calls, 1);
        assert_eq!(totals.by_server["supabase"].calls, 1);
        assert!(
            totals.by_server["supabase"].raw_bytes > totals.by_server["supabase"].measured_bytes
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn record_run_usage_tracks_folded_child_bytes_in_server_and_daily_totals() {
        let tmp = std::env::temp_dir().join(format!("mcphub-run-usage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("client-usage-stats.json");

        let mut tracker = UsageTracker::new(path, "s1".to_string());
        tracker.record_run();
        tracker.record_run_calls(4);
        tracker.record_run_usage(200, 12_000, 50.0, 3_000.0);
        tracker.flush();

        let (totals, _) = tracker.read_shared_totals();
        let run_srv = &totals.by_server[RUN_USAGE_KEY];
        assert_eq!(run_srv.calls, 1);
        assert_eq!(run_srv.raw_bytes, 12_000);
        assert_eq!(run_srv.measured_bytes, 200);
        let savings = shaping_savings(run_srv.raw_bytes, run_srv.measured_bytes);
        assert_eq!(savings["savedBytes"], 11_800);
        let today = today_utc();
        let day_run = &totals.by_day[&today].servers[RUN_USAGE_KEY];
        assert_eq!(day_run.raw_tokens, 3_000.0);
        assert_eq!(day_run.tokens, 50.0);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
