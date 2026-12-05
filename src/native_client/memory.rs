//! Memory source configuration, Claude Code SessionStart hook deduplication, and bootstrap
//! description builder.
//!
//! Direct port of `client/index.js` lines 115-137 and 1618-1787.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::projects::{inside_workspace, lexical_normalize, server_key};

const HOOK_INJECTION_MAX_AGE_SECS: i64 = 10 * 60;

#[derive(Debug, Clone)]
pub struct MemorySource {
    pub server: String,
    pub tool: String,
    pub arguments: Map<String, Value>,
    pub injected_arguments: Option<Map<String, Value>>,
    pub injection_trace: Option<PathBuf>,
    pub implicit: bool,
}

#[derive(Debug, Clone)]
pub enum MemoryConfigResult {
    Source(MemorySource),
    Disabled,
    Error(String),
}

/// Resolves the default `MemoryPilot` preset (including `MEMORYPILOT_DB` and `~/.MemoryPilot/state`).
pub fn default_memory_preset(home_dir: &Path) -> MemorySource {
    let trace_path = if let Some(db) = std::env::var_os("MEMORYPILOT_DB").filter(|v| !v.is_empty())
    {
        PathBuf::from(db)
            .parent()
            .map(|p| p.join("session-hook-injections.json"))
            .unwrap_or_else(|| PathBuf::from("session-hook-injections.json"))
    } else {
        let root = home_dir.join(".MemoryPilot");
        if root.join("state").exists() {
            root.join("state").join("session-hook-injections.json")
        } else {
            root.join("session-hook-injections.json")
        }
    };

    let mut arguments = Map::new();
    arguments.insert("mode".to_string(), json!("safe"));
    arguments.insert("compact".to_string(), json!(true));

    let mut injected = Map::new();
    injected.insert("episodes_only".to_string(), json!(true));

    MemorySource {
        server: "MemoryPilot".to_string(),
        tool: "recall".to_string(),
        arguments,
        injected_arguments: Some(injected),
        injection_trace: Some(trace_path),
        implicit: true,
    }
}

/// Reads `settings.memory` from `config.json`.
pub fn read_memory_source(hub_config_path: &Path, home_dir: &Path) -> MemoryConfigResult {
    let preset = default_memory_preset(home_dir);
    let raw = match std::fs::read_to_string(hub_config_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return MemoryConfigResult::Source(preset);
        }
        Err(err) => {
            return MemoryConfigResult::Error(format!(
                "settings.memory cannot be read: {}: {err}",
                hub_config_path.display()
            ));
        }
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(err) => {
            return MemoryConfigResult::Error(format!(
                "settings.memory cannot be read: {} is not valid JSON ({err}).",
                hub_config_path.display()
            ));
        }
    };
    let Some(setting) = parsed.get("settings").and_then(|s| s.get("memory")) else {
        return MemoryConfigResult::Source(preset);
    };
    if setting == &Value::Bool(false) {
        return MemoryConfigResult::Disabled;
    }

    let invalid = |reason: String| {
        MemoryConfigResult::Error(format!(
            "settings.memory in {} is invalid: {reason}. Write false for no memory server, or {{ \"server\": \"name\", \"tool\": \"name\" }} with optional \"arguments\" (an object) and \"injectionTrace\" (an absolute path).",
            hub_config_path.display()
        ))
    };

    let Some(obj) = setting.as_object() else {
        return invalid("it must be false or an object".to_string());
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "server" | "tool" | "arguments" | "injectionTrace"
        ) {
            return invalid(format!("\"{key}\" is not a known field"));
        }
    }
    let Some(server) = obj
        .get("server")
        .and_then(Value::as_str)
        .filter(|s| !server_key(s).is_empty())
    else {
        return invalid("\"server\" must be a server name".to_string());
    };

    let matches_preset = server_key(server) == server_key(&preset.server);
    let tool = match obj.get("tool") {
        Some(v) => match v.as_str().filter(|s| !s.trim().is_empty()) {
            Some(s) => s.to_string(),
            None => return invalid("\"tool\" must be a tool name".to_string()),
        },
        None if matches_preset => preset.tool.clone(),
        None => return invalid("\"tool\" must be a tool name".to_string()),
    };

    let fixed_args = match obj.get("arguments") {
        None => None,
        Some(Value::Object(m)) => Some(m.clone()),
        Some(_) => return invalid("\"arguments\" must be an object".to_string()),
    };

    let trace_override = match obj.get("injectionTrace") {
        None => None,
        Some(Value::String(p)) if Path::new(p).is_absolute() => Some(PathBuf::from(p)),
        Some(_) => return invalid("\"injectionTrace\" must be an absolute path".to_string()),
    };

    let inherit_preset = matches_preset && tool == preset.tool;
    MemoryConfigResult::Source(MemorySource {
        server: server.to_string(),
        tool,
        arguments: fixed_args.unwrap_or_else(|| {
            if inherit_preset {
                preset.arguments
            } else {
                Map::new()
            }
        }),
        injected_arguments: if inherit_preset {
            preset.injected_arguments
        } else {
            None
        },
        injection_trace: trace_override.or({
            if inherit_preset {
                preset.injection_trace
            } else {
                None
            }
        }),
        implicit: false,
    })
}

/// Checks whether a SessionStart trace rooted at `root` covers `candidate`.
pub fn trace_covers(candidate: &str, root: &str, home_dir: &Path) -> bool {
    let trim_sep = |p: &Path| -> String {
        let mut s = lexical_normalize(p).to_string_lossy().to_string();
        while s.len() > 1 && (s.ends_with('/') || s.ends_with('\\')) {
            if cfg!(windows) && s.len() == 3 && s.as_bytes()[1] == b':' {
                break;
            }
            s.pop();
        }
        if s.is_empty() {
            std::path::MAIN_SEPARATOR.to_string()
        } else {
            s
        }
    };
    let cand = trim_sep(Path::new(candidate));
    let base = trim_sep(Path::new(root));
    if cand == base {
        return true;
    }
    let home = trim_sep(home_dir);
    let is_fs_root = Path::new(&base).parent().is_none();
    if is_fs_root || base == home {
        return false;
    }
    inside_workspace(&cand, &base)
}

/// Checks whether the Claude Code SessionStart hook injected memory for `workspace` within the
/// last 10 minutes. Returns the ISO timestamp string if so.
pub fn recent_hook_injection(
    trace_path: Option<&Path>,
    workspace: &str,
    client_name: &str,
    home_dir: &Path,
) -> Option<String> {
    if !super::routing::reads_instructions(Some(client_name)) {
        return None;
    }
    let path = trace_path?;
    let text = std::fs::read_to_string(path).ok()?;
    let traces: Value = serde_json::from_str(&text).ok()?;
    let map = traces.as_object()?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    for (root, at_val) in map {
        let Some(at_str) = at_val.as_str() else {
            continue;
        };
        if !trace_covers(workspace, root, home_dir) {
            continue;
        }
        if let Some(ts) = parse_iso8601_utc_secs(at_str) {
            let age = now_secs - ts;
            if (0..HOOK_INJECTION_MAX_AGE_SECS).contains(&age) {
                return Some(at_str.to_string());
            }
        }
    }
    None
}

/// Formats `mcphub_bootstrap`'s tool description according to the configured memory source.
pub fn bootstrap_description(source: Option<&MemorySource>) -> String {
    let memory = match source {
        Some(src) => {
            let when_injected = if src.injected_arguments.is_some() {
                "only the episodes matching hints"
            } else {
                "nothing is recalled again"
            };
            let hook_note = if src.injection_trace.is_some() {
                format!(
                    " (in Claude Code, when the {} SessionStart hook injected it in the last 10 minutes, {when_injected})",
                    src.server
                )
            } else {
                String::new()
            };
            format!(
                ", then recalls compact {} context{hook_note}. This is the only tool that triggers {} implicitly.",
                src.server, src.server
            )
        }
        None => ".".to_string(),
    };
    format!(
        "Call once per conversation. Resolves project aliases and permissions{memory} When the result has securityAlerts, tell the user which tools McpHub blocked and why."
    )
}

/// Formats a memory lookup failure, silencing missing implicit default server (`MemoryPilot`).
pub fn memory_failure(
    source: &MemorySource,
    hub_config_path: &Path,
    message: &str,
) -> Option<String> {
    if !super::suggestions::is_unknown_server_text(message) {
        return Some(message.to_string());
    }
    if source.implicit {
        return None;
    }
    Some(format!(
        "{message} Fix settings.memory.server in {}, or set settings.memory to false.",
        hub_config_path.display()
    ))
}

/// Minimal ISO-8601 UTC timestamp parser (`YYYY-MM-DDTHH:MM:SS[.sss]Z` or `±HH:MM`).
fn parse_iso8601_utc_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        rest = &after_dot[digits..];
    }
    let tz_offset_secs: i64 = if rest == "Z" || rest == "z" || rest.is_empty() {
        0
    } else if rest.len() >= 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let th: i64 = rest[1..3].parse().ok()?;
        let tm: i64 = rest[4..6].parse().ok()?;
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_config_and_hook_dedup_work() {
        let tmp = std::env::temp_dir().join(format!("mcphub-mem-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let proj = tmp.join("app");
        let sub = proj.join("src");
        std::fs::create_dir_all(&sub).unwrap();

        let cfg_path = tmp.join("config.json");
        match read_memory_source(&cfg_path, &tmp) {
            MemoryConfigResult::Source(src) => {
                assert_eq!(src.server, "MemoryPilot");
                assert!(src.implicit);
                assert!(bootstrap_description(Some(&src)).contains("MemoryPilot"));
                assert_eq!(
                    memory_failure(&src, &cfg_path, "Unknown server: MemoryPilot"),
                    None
                );
            }
            other => panic!("expected default preset, got {other:?}"),
        }

        std::fs::write(&cfg_path, r#"{"settings":{"memory":false}}"#).unwrap();
        assert!(matches!(
            read_memory_source(&cfg_path, &tmp),
            MemoryConfigResult::Disabled
        ));

        let trace_path = tmp.join("traces.json");
        let now = super::super::usage::now_iso_utc();
        std::fs::write(
            &trace_path,
            json!({ proj.to_string_lossy().to_string(): now }).to_string(),
        )
        .unwrap();

        assert!(recent_hook_injection(
            Some(&trace_path),
            &sub.to_string_lossy(),
            "claude-code",
            &tmp
        )
        .is_some());
        assert!(recent_hook_injection(
            Some(&trace_path),
            &sub.to_string_lossy(),
            "cursor-vscode",
            &tmp
        )
        .is_none());
        // Home root itself never covers child projects.
        assert!(!trace_covers(
            &sub.to_string_lossy(),
            &tmp.to_string_lossy(),
            &tmp
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
