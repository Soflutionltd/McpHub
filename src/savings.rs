//! The Savings tab of the dashboard: what McpHub saved, per day, against the servers connected
//! directly to the agent, in three scenarios:
//!
//! - realistic: each session would have loaded, in full, the servers it actually called;
//! - theoretical: every conversation would have loaded every enabled server in full;
//! - Claude Code: every conversation would have listed every tool by name only (Claude Code
//!   loads schemas on demand), which can come out below what McpHub's own tools cost.
//!
//! Each subtracts what McpHub's own tools cost in the catalog (measured by the client from
//! tools/list), and all three add the tokens McpHub cut from tool results. Tokens are bytes
//! divided by four, as everywhere else in the dashboard.
//!
//! Two files are kept beside the statistics, so the past does not move: `catalog-daily.json`,
//! the size of every enabled server on each day (taken once an hour), and `fx-daily.json`, the
//! ECB euro reference rates (fetched at most twice a day, the public 90-day file: nothing about
//! the user is sent). A day with no catalog taken on or before it is not measured.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};

const CATALOG_FILE: &str = "catalog-daily.json";
const FX_FILE: &str = "fx-daily.json";
/// Days kept in both files, as in the client's statistics.
const DAYS_KEPT: usize = 400;
const ECB_URL: &str = "https://www.ecb.europa.eu/stats/eurofxref/eurofxref-hist-90d.xml";
/// The ECB publishes once a working day: twice a day is enough.
const FX_REFRESH_SECS: u64 = 12 * 3600;
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(3600);
/// Sessions a client notes per day, at most (`sessionsPerDayKept` in the client).
const SESSIONS_PER_DAY: usize = 500;

/// One server's size in a direct catalog, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ServerSize {
    /// Its tools as tools/list gives them: what a client that loads everything puts in context.
    full: u64,
    /// One `mcp__<server>__<tool>` line per tool: what Claude Code lists before loading any.
    names: u64,
    tools: u64,
}

/// The enabled servers of `config.json` with their size, from the schema cache. `None` when
/// the cache cannot be read: nothing is measured then.
fn measure_catalog(hub_dir: &Path) -> Option<BTreeMap<String, ServerSize>> {
    let cache: Value =
        serde_json::from_str(&std::fs::read_to_string(hub_dir.join("schema-cache.json")).ok()?)
            .ok()?;
    let config = crate::config::read_raw(&hub_dir.join("config.json")).ok()??;
    let configured = config.get("mcpServers").and_then(Value::as_object)?;
    let mut sizes = BTreeMap::new();
    for (name, tools) in cache.get("servers").and_then(Value::as_object)? {
        let enabled = configured
            .get(name)
            .is_some_and(|server| server.get("disabled") != Some(&json!(true)));
        if !enabled {
            continue;
        }
        let mut size = ServerSize::default();
        for tool in tools.as_array().into_iter().flatten() {
            let tool_name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            size.full += tool.to_string().len() as u64;
            size.names += format!("mcp__{}__{}\n", name, tool_name).len() as u64;
            size.tools += 1;
        }
        sizes.insert(name.clone(), size);
    }
    Some(sizes)
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}))
}

/// Written whole then renamed, readable by the user only.
fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(value.to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&temporary);
        format!("{} could not be written: {}", path.display(), e)
    })
}

/// Keeps the `DAYS_KEPT` latest days of a `{day: ...}` map.
fn prune(days: &mut Map<String, Value>) {
    let mut names: Vec<String> = days.keys().cloned().collect();
    names.sort();
    for old in names.iter().take(names.len().saturating_sub(DAYS_KEPT)) {
        days.remove(old);
    }
}

/// Today's catalog, written over any taken earlier today: the last one of the day stands.
pub fn snapshot_catalog(hub_dir: &Path, today: &str) -> Result<(), String> {
    let sizes = measure_catalog(hub_dir).ok_or("the schema cache or config.json is unreadable")?;
    let path = hub_dir.join(CATALOG_FILE);
    let mut file = read_json(&path);
    let days = file
        .as_object_mut()
        .ok_or("catalog-daily.json is not an object")?
        .entry("days")
        .or_insert_with(|| json!({}));
    let days = days
        .as_object_mut()
        .ok_or("catalog-daily.json days is not an object")?;
    let servers: Map<String, Value> = sizes
        .into_iter()
        .map(|(name, size)| {
            (
                name,
                json!({"fullBytes": size.full, "nameBytes": size.names, "tools": size.tools}),
            )
        })
        .collect();
    days.insert(today.to_string(), Value::Object(servers));
    prune(days);
    write_json(&path, &file)
}

/// The USD rate of each day in an ECB `eurofxref` file (`<Cube time='…'>` then
/// `<Cube currency='USD' rate='…'/>`).
fn parse_ecb(xml: &str) -> BTreeMap<String, f64> {
    let attribute = |tag: &str, name: &str| -> Option<String> {
        let start = tag.find(&format!("{}=", name))? + name.len() + 1;
        let quote = tag[start..].chars().next()?;
        let rest = &tag[start + 1..];
        Some(rest[..rest.find(quote)?].to_string())
    };
    let mut rates = BTreeMap::new();
    let mut day: Option<String> = None;
    for tag in xml.split('<').filter(|tag| tag.starts_with("Cube ")) {
        if let Some(time) = attribute(tag, "time") {
            // A day that is not one drops the rates under it.
            day = Some(time).filter(|t| crate::stats::is_day(t));
        } else if attribute(tag, "currency").as_deref() == Some("USD") {
            let rate = attribute(tag, "rate").and_then(|r| r.parse::<f64>().ok());
            if let (Some(day), Some(rate)) = (&day, rate.filter(|r| r.is_finite() && *r > 0.0)) {
                rates.insert(day.clone(), rate);
            }
        }
    }
    rates
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fetches the ECB's last 90 days when the kept rates are older than `FX_REFRESH_SECS`, and
/// adds them to `fx-daily.json`. Rates already kept stay.
pub async fn refresh_rates(hub_dir: &Path) -> Result<(), String> {
    let path = hub_dir.join(FX_FILE);
    let mut file = read_json(&path);
    let fetched = file.get("fetchedAt").and_then(Value::as_u64).unwrap_or(0);
    if unix_now().saturating_sub(fetched) < FX_REFRESH_SECS {
        return Ok(());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("McpHub/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(ECB_URL)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("ECB rates: HTTP {}", response.status()));
    }
    let rates = parse_ecb(&response.text().await.map_err(|e| e.to_string())?);
    if rates.is_empty() {
        return Err("ECB rates: no USD rate in the file".into());
    }
    let object = file
        .as_object_mut()
        .ok_or("fx-daily.json is not an object")?;
    let days = object.entry("usdPerEur").or_insert_with(|| json!({}));
    let days = days
        .as_object_mut()
        .ok_or("fx-daily.json usdPerEur is not an object")?;
    for (day, rate) in rates {
        days.insert(day, json!(rate));
    }
    prune(days);
    object.insert("fetchedAt".into(), json!(unix_now()));
    write_json(&path, &file)
}

/// Takes the catalog once an hour and keeps the euro rates fresh, for as long as the daemon runs.
/// A failure is logged and tried again at the next round.
pub fn spawn_daemon_task() {
    tokio::spawn(async {
        loop {
            let hub_dir = crate::instance::hub_dir();
            let dir = hub_dir.clone();
            let snapshot = tokio::task::spawn_blocking(move || {
                let today = crate::audit::iso_utc_now();
                snapshot_catalog(&dir, &today[..10])
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            if let Err(e) = snapshot {
                eprintln!("[McpHub][WARN] Savings: catalog not taken: {}", e);
            }
            if let Err(e) = refresh_rates(&hub_dir).await {
                eprintln!("[McpHub][WARN] Savings: euro rates not updated: {}", e);
            }
            tokio::time::sleep(SNAPSHOT_INTERVAL).await;
        }
    });
}

/// The latest entry on or before `day` of a `{day: value}` map.
fn on_or_before<'a>(days: &'a BTreeMap<String, Value>, day: &str) -> Option<&'a Value> {
    days.range(..=day.to_string())
        .next_back()
        .map(|(_, value)| value)
}

fn as_days(value: Option<&Value>) -> BTreeMap<String, Value> {
    value
        .and_then(Value::as_object)
        .map(|days| {
            days.iter()
                .filter(|(day, _)| crate::stats::is_day(day))
                .map(|(day, value)| (day.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn number(value: Option<&Value>) -> u64 {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(0.0)
        .round() as u64
}

/// McpHub's own catalog that day, in bytes: (full, names + routing table). The client stamps
/// it on each day it is used; a day without falls back to the last day before it that has one.
fn hub_catalog(days: &BTreeMap<String, Value>, day: &str) -> Option<(u64, u64)> {
    days.range(..=day.to_string()).rev().find_map(|(_, entry)| {
        let hub = entry.get("hubCatalog")?;
        let full = hub.get("fullBytes")?.as_u64()?;
        let names = hub.get("nameBytes")?.as_u64()? + hub.get("routingBytes")?.as_u64()?;
        Some((full, names))
    })
}

/// The Savings report from `since` (a `YYYY-MM-DD` day, included; `None` = all): one row per
/// day of the client's statistics, in tokens, with the euro rate of that day.
pub fn report(hub_dir: &Path, since: Option<&str>) -> Value {
    let client = read_json(&hub_dir.join(crate::stats::CLIENT_FILE));
    let client_days = as_days(client.get("byDay"));
    let catalogs = as_days(read_json(&hub_dir.join(CATALOG_FILE)).get("days"));
    let fx = read_json(&hub_dir.join(FX_FILE));
    let rates = as_days(fx.get("usdPerEur"));

    let mut capped_days = 0;
    let rows: Vec<Value> = client_days
        .iter()
        .filter(|(day, _)| since.is_none_or(|since| day.as_str() >= since))
        .map(|(day, entry)| {
            let sessions: Vec<Vec<&str>> = entry
                .get("sessions")
                .and_then(Value::as_object)
                .map(|sessions| {
                    sessions
                        .values()
                        .map(|servers| {
                            servers
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                                .collect()
                        })
                        .collect()
                })
                .unwrap_or_default();
            if sessions.len() >= SESSIONS_PER_DAY {
                capped_days += 1;
            }
            let conversations = number(entry.get("conversations")).max(sessions.len() as u64);
            let shaped: u64 = entry
                .get("servers")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(_, server)| {
                    number(server.get("rawTokens")).saturating_sub(number(server.get("tokens")))
                })
                .sum();
            let catalog = on_or_before(&catalogs, day).and_then(Value::as_object);
            let scenarios = match (catalog, hub_catalog(&client_days, day)) {
                (Some(catalog), Some((hub_full, hub_names))) => {
                    let size = |server: &str, key: &str| {
                        catalog.get(server).map(|s| number(s.get(key))).unwrap_or(0)
                    };
                    let all_full: u64 = catalog.keys().map(|s| size(s, "fullBytes")).sum();
                    let all_names: u64 = catalog.keys().map(|s| size(s, "nameBytes")).sum();
                    let realistic: u64 = sessions
                        .iter()
                        .map(|servers| {
                            let direct: u64 = servers.iter().map(|s| size(s, "fullBytes")).sum();
                            direct.saturating_sub(hub_full) / 4
                        })
                        .sum();
                    let theoretical = conversations * (all_full.saturating_sub(hub_full) / 4);
                    // Signed: McpHub's names and routing table can cost more than the direct names.
                    let claude_code =
                        conversations as i64 * ((all_names as i64 - hub_names as i64) / 4);
                    json!({
                        "realistic": realistic,
                        "theoretical": theoretical,
                        "claudeCode": claude_code,
                    })
                }
                _ => Value::Null,
            };
            json!({
                "day": day,
                "conversations": conversations,
                "sessions": sessions.len(),
                "catalogTokens": scenarios,
                "shapedTokens": shaped,
                "usdPerEur": on_or_before(&rates, day),
            })
        })
        .collect();

    json!({
        "since": since,
        "days": rows,
        "catalogSince": catalogs.keys().next(),
        "sessionsCappedDays": capped_days,
        "ratesFetchedAt": fx.get("fetchedAt"),
        "ratesSource": ECB_URL,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mcphub-savings-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ecb_rates_are_read_per_day() {
        let xml = r#"<gesmes:Envelope><Cube><Cube time='2026-12-03'><Cube currency='USD' rate='1.0827'/><Cube currency='JPY' rate='160.1'/></Cube><Cube time="2026-12-02"><Cube currency="USD" rate="1.0856"/></Cube><Cube time='bad'><Cube currency='USD' rate='9'/></Cube></Cube></gesmes:Envelope>"#;
        let rates = parse_ecb(xml);
        assert_eq!(rates.get("2026-12-03"), Some(&1.0827));
        assert_eq!(rates.get("2026-12-02"), Some(&1.0856));
        // A rate under a day that is not one is dropped, never given to the day before.
        assert_eq!(rates.len(), 2);
    }

    #[test]
    fn the_catalog_counts_enabled_servers_only() {
        let dir = home("catalog");
        std::fs::write(
            dir.join("config.json"),
            r#"{"mcpServers":{"db":{"command":"x"},"off":{"command":"y","disabled":true}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("schema-cache.json"),
            r#"{"servers":{"db":[{"name":"read"},{"name":"write"}],"off":[{"name":"x"}],"gone":[{"name":"y"}]}}"#,
        )
        .unwrap();
        snapshot_catalog(&dir, "2026-12-04").unwrap();
        let file = read_json(&dir.join(CATALOG_FILE));
        let day = &file["days"]["2026-12-04"];
        assert_eq!(day.as_object().unwrap().len(), 1);
        assert_eq!(day["db"]["tools"], 2);
        assert_eq!(
            day["db"]["fullBytes"],
            (r#"{"name":"read"}"#.len() + r#"{"name":"write"}"#.len()) as u64
        );
        assert_eq!(
            day["db"]["nameBytes"],
            ("mcp__db__read\n".len() + "mcp__db__write\n".len()) as u64
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_three_scenarios_per_day() {
        let dir = home("report");
        std::fs::write(
            dir.join(CATALOG_FILE),
            r#"{"days":{"2026-12-02":{"big":{"fullBytes":40000,"nameBytes":400},"small":{"fullBytes":4000,"nameBytes":200}}}}"#,
        )
        .unwrap();
        std::fs::write(dir.join(FX_FILE), r#"{"usdPerEur":{"2026-12-02":1.08}}"#).unwrap();
        std::fs::write(
            dir.join(crate::stats::CLIENT_FILE),
            r#"{"byDay":{
                "2026-12-01":{"conversations":3,"servers":{"big":{"rawTokens":500,"tokens":100}}},
                "2026-12-03":{"conversations":2,
                  "hubCatalog":{"fullBytes":2000,"nameBytes":100,"routingBytes":1000},
                  "sessions":{"a":["big","small"],"b":["small"],"c":["unknown"]},
                  "servers":{"big":{"rawTokens":900,"tokens":300},"small":{"rawTokens":10,"tokens":50}}}
            }}"#,
        )
        .unwrap();
        let report = report(&dir, None);
        let days = report["days"].as_array().unwrap();
        // Before any catalog was taken: not measured, but cut results still count.
        assert_eq!(days[0]["catalogTokens"], Value::Null);
        assert_eq!(days[0]["shapedTokens"], 400);
        assert_eq!(days[0]["usdPerEur"], Value::Null);
        let day = &days[1];
        // Three sessions noted, two bootstraps: three conversations.
        assert_eq!(day["conversations"], 3);
        assert_eq!(day["sessions"], 3);
        // a: 44000 - 2000; b: 4000 - 2000; c: an unknown server costs nothing.
        assert_eq!(day["catalogTokens"]["realistic"], (42_000 + 2_000) / 4);
        assert_eq!(day["catalogTokens"]["theoretical"], 3 * (42_000 / 4));
        // 600 bytes of names against 1100 for McpHub: McpHub costs more there.
        assert_eq!(day["catalogTokens"]["claudeCode"], 3 * (-500 / 4));
        assert_eq!(day["shapedTokens"], 600);
        assert_eq!(day["usdPerEur"], 1.08);
        assert_eq!(report["catalogSince"], "2026-12-02");
        assert_eq!(
            super::report(&dir, Some("2026-12-02"))["days"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
