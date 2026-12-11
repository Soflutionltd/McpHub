//! Memory source configuration, Claude Code SessionStart hook deduplication, and bootstrap
//! description builder.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::projects::{inside_workspace, lexical_normalize, server_key};

const HOOK_INJECTION_MAX_AGE_MS: u64 = 10 * 60 * 1000;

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

/// A per-request identity, never a transport session or a tool argument.
/// The hook and the client agree on a v2 digest, without a shared dependency.
pub(super) struct HookConversation(String);

impl HookConversation {
    pub(super) fn claude(id: &str) -> Option<Self> {
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        {
            return None;
        }
        let digest = Sha256::digest(format!("session-start:v2\0claude\0{id}").as_bytes());
        Some(Self(format!("{digest:x}")))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InjectionTrace {
    version: u8,
    injections: Vec<Injection>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Injection {
    workspace: String,
    conversation_sha256: String,
    at_ms: u64,
}

/// Legacy workspace-only traces and ambiguous receipts are not evidence.
pub(super) fn recent_hook_injection(
    trace_path: Option<&Path>,
    workspace: &str,
    conversation: Option<&HookConversation>,
    home_dir: &Path,
) -> Option<String> {
    let conversation = conversation?;
    let trace: InjectionTrace = serde_json::from_slice(&std::fs::read(trace_path?).ok()?).ok()?;
    if trace.version != 2 || !Path::new(workspace).is_absolute() {
        return None;
    }
    let mut receipts = trace
        .injections
        .iter()
        .filter(|entry| entry.conversation_sha256 == conversation.0);
    let receipt = receipts.next()?;
    if receipts.next().is_some() || !Path::new(&receipt.workspace).is_absolute() {
        return None;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    let at = receipt.at_ms;
    if now.checked_sub(u128::from(at))? >= u128::from(HOOK_INJECTION_MAX_AGE_MS)
        || !trace_covers(workspace, &receipt.workspace, home_dir)
    {
        return None;
    }
    Some(crate::audit::iso_utc(at / 1000, (at % 1000) as u32))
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

        let first = HookConversation::claude("window-one").unwrap();
        let second = HookConversation::claude("window-two").unwrap();
        let read = |conversation| {
            recent_hook_injection(
                Some(&trace_path),
                &sub.to_string_lossy(),
                conversation,
                &tmp,
            )
        };
        assert_eq!(read(Some(&first)), None, "legacy timestamp alone");
        let write = |trace: Value| std::fs::write(&trace_path, trace.to_string()).unwrap();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        // Same fixture as the standalone SessionStart writer.
        let receipt = json!({
            "workspace": proj,
            "conversation_sha256": "3bc81dfac0c82777b1380e8d89b19bf4ff08a65ff18bedfd6e5f06fa10cd6e47",
            "at_ms": now_ms
        });
        write(json!({"version": 2, "injections": [receipt]}));
        assert!(read(Some(&first)).is_some());
        assert_eq!(read(None), None);
        assert_eq!(
            read(Some(&second)),
            None,
            "another window in the same folder"
        );
        assert_eq!(
            recent_hook_injection(
                Some(&trace_path),
                &tmp.to_string_lossy(),
                Some(&first),
                &tmp
            ),
            None
        );
        let mut other = receipt.clone();
        other["conversation_sha256"] = json!(second.0);
        write(json!({"version": 2, "injections": [receipt, other]}));
        assert!(read(Some(&first)).is_some());
        assert!(read(Some(&second)).is_some());
        write(json!({"version": 2, "injections": [receipt, receipt]}));
        assert_eq!(read(Some(&first)), None, "ambiguous receipts");
        write(json!({"version": 3, "injections": [receipt]}));
        assert_eq!(read(Some(&first)), None);
        for at in [now_ms - HOOK_INJECTION_MAX_AGE_MS, now_ms + 60_000] {
            let mut invalid = receipt.clone();
            invalid["at_ms"] = json!(at);
            write(json!({"version": 2, "injections": [invalid]}));
            assert_eq!(read(Some(&first)), None);
        }
        std::fs::write(&trace_path, "{").unwrap();
        assert_eq!(read(Some(&first)), None);
        // Home root itself never covers child projects.
        assert!(!trace_covers(
            &sub.to_string_lossy(),
            &tmp.to_string_lossy(),
            &tmp
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
