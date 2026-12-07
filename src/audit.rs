//! Journal d'audit : une ligne JSON par appel d'outil dans `~/.McpHub/audit.jsonl`.
//!
//! Chaque ligne : date, serveur, outil, décision de permission, statut, durée,
//! arguments masqués (secrets retirés), erreur éventuelle et application appelante
//! (déclarée par le client McpHub, sans valeur de preuve). Rotation automatique.
//!
//! Configuration (`settings.audit` dans config.json) :
//! `{ "enabled": true, "logArguments": true, "maxSizeMb": 10, "keepFiles": 5 }`

use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ARGS_CHARS: usize = 4096;
const MAX_ERROR_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct AuditConfig {
    pub enabled: bool,
    pub log_arguments: bool,
    pub max_size_bytes: u64,
    pub keep_files: usize,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            log_arguments: true,
            max_size_bytes: 10 * 1024 * 1024,
            keep_files: 5,
        }
    }
}

impl AuditConfig {
    pub fn from_json(value: &Value) -> AuditConfig {
        let mut cfg = AuditConfig::default();
        if let Some(b) = value.get("enabled").and_then(|v| v.as_bool()) {
            cfg.enabled = b;
        }
        if let Some(b) = value.get("logArguments").and_then(|v| v.as_bool()) {
            cfg.log_arguments = b;
        }
        if let Some(mb) = value.get("maxSizeMb").and_then(|v| v.as_u64()) {
            cfg.max_size_bytes = mb.clamp(1, 1024) * 1024 * 1024;
        }
        if let Some(k) = value.get("keepFiles").and_then(|v| v.as_u64()) {
            cfg.keep_files = (k as usize).clamp(1, 50);
        }
        cfg
    }
}

#[derive(Debug, Clone, Default)]
pub struct AuditEntry {
    pub server: String,
    pub tool: String,
    pub mode: &'static str,
    /// allow | confirm_requested | confirmed | deny | invalid_token
    pub decision: &'static str,
    /// rule#N | auto:destructive | default
    pub policy: String,
    /// ok | error | cache_hit | blocked | pending
    pub status: &'static str,
    pub duration_ms: Option<u64>,
    pub arguments: Option<Value>,
    /// Arguments renommés par McpHub avant l'appel (`path->project`) : noms seulement, jamais
    /// de valeur.
    pub renamed_arguments: Option<Vec<String>>,
    /// Arguments dont McpHub a corrigé le type avant l'appel (`limit`, `memories[0].importance`) :
    /// noms seulement, jamais de valeur.
    pub coerced_arguments: Option<Vec<String>>,
    pub error: Option<String>,
    /// Tenant (compte client) à l'origine de l'appel ; absent = comptes McpHub.
    pub tenant: Option<String>,
    /// Application qui a fait l'appel (`clientInfo.name` vu par le client McpHub, ex. `cursor`).
    /// Déclarée par l'appelant : elle sert à tracer, jamais à autoriser.
    pub agent: Option<String>,
    /// Client arrivé par l'accès distant (nom et identifiant OAuth) ; absent = client local.
    pub remote_client: Option<String>,
}

pub struct AuditLogger {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

pub fn default_path() -> PathBuf {
    crate::instance::hub_dir().join("audit.jsonl")
}

impl AuditLogger {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// Écrit l'entrée en tâche de fond (n'attend jamais le disque).
    pub fn record(&self, cfg: &AuditConfig, entry: AuditEntry) {
        if !cfg.enabled {
            return;
        }
        let line = format_entry(cfg, &entry);
        let path = self.path.clone();
        let lock = self.lock.clone();
        let max = cfg.max_size_bytes;
        let keep = cfg.keep_files;
        let write = move || {
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = append_line(&path, &line, max, keep) {
                eprintln!("[McpHub][WARN] audit: ecriture impossible: {}", e);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(write);
            }
            Err(_) => write(),
        }
    }
}

pub fn format_entry(cfg: &AuditConfig, e: &AuditEntry) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut obj = json!({
        "ts": iso_utc(now.as_secs(), now.subsec_millis()),
        "server": e.server,
        "tool": e.tool,
        "mode": e.mode,
        "decision": e.decision,
        "policy": e.policy,
        "status": e.status,
    });
    if let Some(d) = e.duration_ms {
        obj["duration_ms"] = json!(d);
    }
    if let Some(t) = &e.tenant {
        obj["tenant"] = json!(t);
    }
    if let Some(a) = &e.agent {
        obj["agent"] = json!(a);
    }
    if let Some(c) = &e.remote_client {
        obj["remote_client"] = json!(c);
    }
    if cfg.log_arguments {
        if let Some(args) = &e.arguments {
            obj["args"] = safe_arguments(args);
        }
    }
    if let Some(renamed) = &e.renamed_arguments {
        obj["renamed_arguments"] = json!(renamed);
    }
    if let Some(coerced) = &e.coerced_arguments {
        obj["coerced_arguments"] = json!(coerced);
    }
    if let Some(err) = &e.error {
        obj["error"] = json!(truncate(
            &crate::redaction::redact_text(err),
            MAX_ERROR_CHARS
        ));
    }
    obj.to_string()
}

/// Arguments sans secrets, et tronqués s'ils sont trop longs.
/// Deux passes : par nom de clé (api_key, token...), puis sur le contenu de chaque texte
/// (un "Bearer ghp_..." ou "sk_live_..." caché dans un champ `body` ou `query`).
pub fn safe_arguments(args: &Value) -> Value {
    let redacted = redact_string_leaves(&crate::redaction::redact_json_value(args));
    let text = redacted.to_string();
    if text.chars().count() <= MAX_ARGS_CHARS {
        redacted
    } else {
        json!({ "_truncated": true, "preview": truncate(&text, MAX_ARGS_CHARS) })
    }
}

fn redact_string_leaves(value: &Value) -> Value {
    match value {
        Value::String(s) => {
            let redacted = crate::redaction::redact_text(s);
            // redact_text recolle les mots avec un seul espace : ne garder sa version
            // que si elle a réellement masqué quelque chose.
            if redacted.contains("[REDACTED") {
                Value::String(redacted)
            } else {
                Value::String(s.clone())
            }
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_string_leaves).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_string_leaves(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    crate::util::truncate_chars(s, max, "…")
}

fn append_line(path: &PathBuf, line: &str, max: u64, keep: usize) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Plusieurs processus McpHub (une fenêtre Cursor = un processus stdio, plus le daemon)
    // écrivent le même fichier : verrou inter-processus pour la rotation et l'écriture.
    let lock_path = path.with_extension("jsonl.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    lock_file.lock()?;
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= max {
            rotate(path, keep);
        }
    }
    let is_new = !path.exists();
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if is_new {
        crate::vault::restrict_permissions(path);
    }
    // Une seule écriture : la ligne et son retour à la ligne ne peuvent pas être séparés.
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    file.write_all(buf.as_bytes())?;
    drop(file);
    let _ = lock_file.unlock();
    Ok(())
}

fn rotated_name(path: &Path, n: usize) -> PathBuf {
    path.with_extension(format!("{}.jsonl", n))
}

fn rotate(path: &Path, keep: usize) {
    let _ = fs::remove_file(rotated_name(path, keep));
    for n in (1..keep).rev() {
        let from = rotated_name(path, n);
        if from.exists() {
            let _ = fs::rename(&from, rotated_name(path, n + 1));
        }
    }
    let _ = fs::rename(path, rotated_name(path, 1));
}

/// Date ISO 8601 UTC courante.
pub fn iso_utc_now() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    iso_utc(d.as_secs(), d.subsec_millis())
}

/// Date ISO 8601 UTC sans dépendance (algorithme de Howard Hinnant).
pub fn iso_utc(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y, mo, d, h, m, s, millis
    )
}

/// Query filters shared by `McpHub audit` and `GET /api/audit`.
#[derive(Debug, Clone, Default)]
pub struct AuditQuery {
    pub server: Option<String>,
    pub tool: Option<String>,
    pub decision: Option<String>,
    pub tenant: Option<String>,
    pub agent: Option<String>,
    /// Exact status (`ok`, `error`, `tool_error`, `blocked`, ...), or alias `failed` (server
    /// failures shown in Statistics > Failures) or `mistake` (caller mistakes shown in Measures).
    pub status: Option<String>,
    /// Server failure kind (`tool`, `timeout`, `connection`, `rate_limit`, `auth`).
    pub kind: Option<String>,
    /// Normalized failure cause (as returned by `quality::cause_of` or `(no message logged)`).
    pub cause: Option<String>,
    /// Normalized lower bound (`YYYY-MM-DD` or ISO-8601 UTC timestamp, inclusive).
    pub since: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct AuditQueryResult {
    /// Matching entries, ordered newest-first.
    pub entries: Vec<Value>,
    pub has_more: bool,
}

/// Parses a `since` filter: a day (`YYYY-MM-DD`), an ISO-8601 UTC timestamp, or a relative
/// duration (`30m`, `1h`, `24h`, `7d`).
pub fn parse_since(raw: &str) -> Result<String, String> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    parse_since_at(raw, now_secs)
}

fn parse_since_at(raw: &str, now_secs: u64) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("since cannot be empty".into());
    }
    if crate::stats::is_day(trimmed) {
        return Ok(trimmed.to_string());
    }
    if trimmed.len() >= 19
        && crate::stats::is_day(&trimmed[..10])
        && trimmed.as_bytes()[10] == b'T'
        && trimmed[11..]
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.' | b'Z' | b'+' | b'-'))
    {
        return Ok(trimmed.to_string());
    }
    if trimmed.len() >= 2 {
        let (num_part, unit) = trimmed.split_at(trimmed.len() - 1);
        if !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit()) {
            let n: u64 = num_part
                .parse()
                .map_err(|_| "since duration is too large".to_string())?;
            let secs = match unit.to_ascii_lowercase().as_str() {
                "m" if (1..=52_560_000).contains(&n) => Some(n.saturating_mul(60)),
                "h" if (1..=876_000).contains(&n) => Some(n.saturating_mul(3600)),
                "d" if (1..=36_500).contains(&n) => Some(n.saturating_mul(86_400)),
                _ => None,
            };
            if let Some(delta) = secs {
                return Ok(iso_utc(now_secs.saturating_sub(delta), 0));
            }
        }
    }
    Err("since must be YYYY-MM-DD, an ISO timestamp, or a duration like 1h or 7d".into())
}

fn matches_entry(v: &Value, q: &AuditQuery) -> bool {
    let eq_opt = |key: &str, want: &Option<String>| match want {
        Some(w) => v
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|x| x.eq_ignore_ascii_case(w)),
        None => true,
    };
    if !eq_opt("server", &q.server)
        || !eq_opt("tool", &q.tool)
        || !eq_opt("decision", &q.decision)
        || !eq_opt("tenant", &q.tenant)
    {
        return false;
    }
    if let Some(want_agent) = &q.agent {
        let actual = v
            .get("agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if want_agent == crate::quality::UNKNOWN_CLIENT {
            if actual.is_some() {
                return false;
            }
        } else if !actual.is_some_and(|a| a.eq_ignore_ascii_case(want_agent)) {
            return false;
        }
    }
    let status = v.get("status").and_then(Value::as_str).unwrap_or("");
    let error = v
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if let Some(want_status) = &q.status {
        let matched = if want_status.eq_ignore_ascii_case("failed") {
            crate::quality::failure_kind(status, error).is_some()
        } else if want_status.eq_ignore_ascii_case("mistake") {
            !error.is_empty() && crate::quality::mistake_of(error).is_some()
        } else {
            status.eq_ignore_ascii_case(want_status)
        };
        if !matched {
            return false;
        }
    }
    if let Some(want_kind) = &q.kind {
        let actual = crate::quality::failure_kind(status, error);
        if !actual.is_some_and(|k| k.eq_ignore_ascii_case(want_kind)) {
            return false;
        }
    }
    if let Some(want_cause) = &q.cause {
        if crate::quality::failure_kind(status, error).is_none() {
            return false;
        }
        let actual_cause = if error.is_empty() {
            crate::quality::NO_MESSAGE.to_string()
        } else {
            crate::quality::cause_of(error)
        };
        if actual_cause != *want_cause {
            return false;
        }
    }
    true
}

/// Reads `audit.jsonl` and its rotated files newest-first, stopping as soon as `q.limit`
/// matching entries are found or timestamps fall before `q.since`.
pub fn query(hub_dir: &Path, q: &AuditQuery) -> AuditQueryResult {
    let limit = q.limit.max(1);
    let live = hub_dir.join("audit.jsonl");
    let mut files = Vec::new();
    if live.is_file() {
        files.push(live.clone());
    }
    for n in 1..=50 {
        let rotated = rotated_name(&live, n);
        if rotated.is_file() {
            files.push(rotated);
        }
    }

    let mut entries = Vec::new();
    let mut has_more = false;
    'files: for file in files {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        for line in content.lines().rev() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let Some(since) = &q.since {
                let Some(ts) = v.get("ts").and_then(Value::as_str) else {
                    continue;
                };
                if ts < since.as_str() {
                    break 'files;
                }
            }
            if !matches_entry(&v, q) {
                continue;
            }
            if entries.len() < limit {
                entries.push(v);
            } else {
                has_more = true;
                break 'files;
            }
        }
    }

    AuditQueryResult { entries, has_more }
}

/// `McpHub audit [--tail N] [--server S] [--tool T] [--status S] [--kind K] [--since S] [--decision D] [--tenant ID] [--agent A] [--json]`
pub fn run_cli(args: &[String]) -> i32 {
    let mut q = AuditQuery {
        limit: 30,
        ..Default::default()
    };
    let mut raw = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--tail" | "-n" => {
                q.limit = it
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .unwrap_or(q.limit);
            }
            "--server" => q.server = it.next().cloned(),
            "--tool" => q.tool = it.next().cloned(),
            "--decision" => q.decision = it.next().cloned(),
            "--tenant" => q.tenant = it.next().cloned(),
            "--agent" => q.agent = it.next().cloned(),
            "--status" => q.status = it.next().cloned(),
            "--kind" => match it.next() {
                Some(k)
                    if crate::quality::VALID_FAILURE_KINDS
                        .iter()
                        .any(|valid| valid.eq_ignore_ascii_case(k)) =>
                {
                    q.kind = Some(k.to_ascii_lowercase());
                }
                _ => {
                    eprintln!(
                        "Invalid --kind (expected one of: {}).",
                        crate::quality::VALID_FAILURE_KINDS.join(", ")
                    );
                    return 2;
                }
            },
            "--since" => match it.next().map(|s| parse_since(s)) {
                Some(Ok(ts)) => q.since = Some(ts),
                Some(Err(err)) => {
                    eprintln!("Invalid --since: {}.", err);
                    return 2;
                }
                None => {
                    eprintln!("--since requires a value (e.g. 1h, 24h, 7d, 2026-12-07).");
                    return 2;
                }
            },
            "--json" => raw = true,
            _ => {}
        }
    }
    let hub_dir = crate::instance::hub_dir();
    let path = hub_dir.join("audit.jsonl");
    if !path.exists() && !rotated_name(&path, 1).exists() {
        println!("Aucun journal d'audit pour l'instant ({}).", path.display());
        return 0;
    }
    let mut rows = query(&hub_dir, &q).entries;
    rows.reverse();
    for v in &rows {
        if raw {
            println!("{}", v);
            continue;
        }
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let dur = v
            .get("duration_ms")
            .and_then(|x| x.as_u64())
            .map(|d| format!(" {}ms", d))
            .unwrap_or_default();
        let err = v
            .get("error")
            .and_then(|x| x.as_str())
            .map(|e| format!("  ! {}", e))
            .unwrap_or_default();
        let tenant = v
            .get("tenant")
            .and_then(|x| x.as_str())
            .map(|t| format!("[{}] ", t))
            .unwrap_or_default();
        let agent = v
            .get("agent")
            .and_then(|x| x.as_str())
            .map(|a| format!("{} > ", a))
            .unwrap_or_default();
        println!(
            "{}  {:<9} {:<18} {}{}{}/{}{}{}",
            s("ts"),
            s("status"),
            s("decision"),
            tenant,
            agent,
            s("server"),
            s("tool"),
            dur,
            err
        );
    }
    if rows.is_empty() {
        println!("Aucune entree ne correspond.");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calling_agent_is_logged_when_known() {
        let cfg = AuditConfig::default();
        let mut entry = AuditEntry {
            server: "flaky".into(),
            tool: "ping_me".into(),
            agent: Some("cursor".into()),
            ..Default::default()
        };
        let line: Value = serde_json::from_str(&format_entry(&cfg, &entry)).unwrap();
        assert_eq!(line["agent"], "cursor");
        entry.agent = None;
        let line: Value = serde_json::from_str(&format_entry(&cfg, &entry)).unwrap();
        assert!(line.get("agent").is_none());
    }

    #[test]
    fn iso_dates() {
        assert_eq!(iso_utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(951_782_400, 5), "2000-02-29T00:00:00.005Z");
        assert_eq!(iso_utc(1_792_454_400, 0), "2026-10-20T00:00:00.000Z");
    }

    #[test]
    fn secrets_are_redacted_and_long_args_truncated() {
        let args = json!({ "api_key": "sk_live_abcdefghijklmnop", "query": "facture" });
        let safe = safe_arguments(&args);
        assert_eq!(safe["query"], "facture");
        assert!(safe["api_key"].as_str().unwrap().starts_with("[REDACTED"));

        let hidden = json!({
            "body": "Authorization: Bearer ghp_abcdefghijklmnopqrstuvwxyz123456",
            "text": "voici sk_live_abcdefghijklmnop merci",
            "note": "facture   avril"
        });
        let safe = safe_arguments(&hidden);
        assert!(!safe.to_string().contains("ghp_abcdefghijklmnop"));
        assert!(!safe.to_string().contains("sk_live_abcdefghijklmnop"));
        assert_eq!(safe["note"], "facture   avril");

        let big = json!({ "text": "x".repeat(10_000) });
        let safe = safe_arguments(&big);
        assert_eq!(safe["_truncated"], true);
    }

    #[test]
    fn writes_and_rotates() {
        let dir = std::env::temp_dir().join(format!("mcphub-audit-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("audit.jsonl");
        let cfg = AuditConfig {
            max_size_bytes: 200,
            keep_files: 2,
            ..AuditConfig::default()
        };
        for i in 0..20 {
            let entry = AuditEntry {
                server: "github".into(),
                tool: format!("tool_{}", i),
                mode: "discover",
                decision: "allow",
                policy: "default".into(),
                status: "ok",
                ..Default::default()
            };
            append_line(
                &path,
                &format_entry(&cfg, &entry),
                cfg.max_size_bytes,
                cfg.keep_files,
            )
            .unwrap();
        }
        assert!(path.exists());
        assert!(rotated_name(&path, 1).exists());
        assert!(rotated_name(&path, 2).exists());
        assert!(!rotated_name(&path, 3).exists());
        let last = fs::read_to_string(&path).unwrap();
        assert!(last.contains("tool_19"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_since_accepts_days_iso_and_durations_and_rejects_garbage() {
        let now = 1_796_662_800u64; // 2026-12-07T17:00:00Z
        assert_eq!(parse_since_at("2026-12-01", now).unwrap(), "2026-12-01");
        assert_eq!(
            parse_since_at("2026-12-07T10:30:00Z", now).unwrap(),
            "2026-12-07T10:30:00Z"
        );
        assert_eq!(
            parse_since_at("1h", now).unwrap(),
            iso_utc(now - 3600, 0)
        );
        assert_eq!(
            parse_since_at("30m", now).unwrap(),
            iso_utc(now - 1800, 0)
        );
        assert_eq!(
            parse_since_at("7d", now).unwrap(),
            iso_utc(now - 7 * 86_400, 0)
        );
        assert!(parse_since_at("", now).is_err());
        assert!(parse_since_at("0h", now).is_err());
        assert!(parse_since_at("yesterday", now).is_err());
        assert!(parse_since_at("2026-12-07;rm", now).is_err());
    }

    #[test]
    fn query_reads_rotated_files_newest_first_and_filters() {
        let dir = std::env::temp_dir().join(format!("mcphub-audit-query-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let rotated = [
            r#"{"ts":"2026-12-01T10:00:00.000Z","server":"db","tool":"sql","status":"ok","duration_ms":10,"agent":"cursor"}"#,
            r#"{"ts":"2026-12-02T10:00:00.000Z","server":"crawl","tool":"scrape","status":"tool_error","error":"HTTP 429 Too Many Requests","agent":"claude-code"}"#,
        ];
        let live = [
            r#"{"ts":"2026-12-03T09:00:00.000Z","server":"pay","tool":"charge","status":"error","error":"HTTP 401 Unauthorized","agent":"cursor"}"#,
            r#"{"ts":"2026-12-03T10:00:00.000Z","server":"db","tool":"sql","status":"blocked","error":"Unknown argument 'x' for db/sql"}"#,
            r#"{"ts":"2026-12-03T11:00:00.000Z","server":"web","tool":"open","status":"tool_error","error":"Error: Tab t42 not found","agent":"cursor"}"#,
        ];
        fs::write(dir.join("audit.1.jsonl"), rotated.join("\n")).unwrap();
        fs::write(dir.join("audit.jsonl"), live.join("\n")).unwrap();

        // Limit + newest-first order across live and rotated files.
        let page = query(
            &dir,
            &AuditQuery {
                limit: 3,
                ..Default::default()
            },
        );
        assert!(page.has_more);
        assert_eq!(page.entries.len(), 3);
        assert_eq!(page.entries[0]["server"], "web");
        assert_eq!(page.entries[2]["server"], "pay");

        // Failure kinds: rate_limit comes from rotated audit.1.jsonl; auth from live.
        let rl = query(
            &dir,
            &AuditQuery {
                kind: Some("rate_limit".into()),
                limit: 10,
                ..Default::default()
            },
        );
        assert!(!rl.has_more);
        assert_eq!(rl.entries.len(), 1);
        assert_eq!(rl.entries[0]["server"], "crawl");

        // status=failed excludes mistakes and ok.
        let failed = query(
            &dir,
            &AuditQuery {
                status: Some("failed".into()),
                since: Some("2026-12-02".into()),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(failed.entries.len(), 3);
        assert_eq!(failed.entries[0]["server"], "web");
        assert_eq!(failed.entries[1]["server"], "pay");
        assert_eq!(failed.entries[2]["server"], "crawl");

        // status=mistake matches only caller mistake.
        let mistakes = query(
            &dir,
            &AuditQuery {
                status: Some("mistake".into()),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(mistakes.entries.len(), 1);
        assert_eq!(mistakes.entries[0]["tool"], "sql");

        // agent=(unknown) matches entries without an agent field.
        let unknown = query(
            &dir,
            &AuditQuery {
                agent: Some(crate::quality::UNKNOWN_CLIENT.into()),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(unknown.entries.len(), 1);
        assert_eq!(unknown.entries[0]["status"], "blocked");

        // cause filter matches normalized failure cause.
        let by_cause = query(
            &dir,
            &AuditQuery {
                server: Some("web".into()),
                cause: Some(crate::quality::cause_of("Error: Tab t9 not found")),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(by_cause.entries.len(), 1);
        assert_eq!(by_cause.entries[0]["tool"], "open");

        let _ = fs::remove_dir_all(&dir);
    }
}
