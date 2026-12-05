//! Native Rust MCP client (`McpHub client` when `MCPHUB_CLIENT=native`).
//!
//! Replaces the per-conversation Node.js MCP client (`client/index.js`, `client/skills.js`,
//! `client/routing.js`, `client/tokens.js`) with a single-threaded Tokio runtime inside the
//! existing `McpHub` binary.
//!
//! Node remains the default client until every JS test suite passes against `MCPHUB_CLIENT=native`
//! and `x86_64-pc-windows-msvc` compiles cleanly in CI.

pub mod memory;
pub mod ordered_json;
pub mod pending;
pub mod projects;
pub mod routing;
pub mod server;
pub mod shaping;
pub mod skills;
pub mod suggestions;
pub mod tokens;
pub mod transport;
pub mod usage;
pub mod utf16;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::io::stdio;
use rmcp::ServiceExt;
use serde_json::Value;

use crate::native_client::pending::PendingCallStore;
use crate::native_client::projects::{server_key, ProjectsState};
use crate::native_client::routing::{routing_servers, RoutingServer};
use crate::native_client::server::{
    build_base_tools, measure_hub_catalog, normalize_server_calls, ClientContext,
    DaemonServerSkillsRelay, NativeClientServer, ProtocolGateTransport,
};
use crate::native_client::shaping::ResultStore;
use crate::native_client::skills::{
    read_relays_server_skills, read_serve_skills_setting, resolve_agents_directory,
    AgentSkillsCatalog, LogFn, ServerSkillsRelay,
};
use crate::native_client::suggestions::SchemaCacheReader;
use crate::native_client::transport::{DaemonBridge, DaemonTarget};
use crate::native_client::usage::UsageTracker;

const USAGE_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// Decides whether `McpHub client` runs the built-in native Rust client (default) or falls back
/// to the legacy Node client (`MCPHUB_CLIENT=node`, or `MCPHUB_CLIENT_ENTRY` pointing to a JS
/// entry point when `MCPHUB_CLIENT` is unset).
fn should_use_native(client_env: Option<&str>, entry_env: Option<&str>) -> bool {
    if let Some(raw) = client_env {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("node") {
            return false;
        }
        if trimmed.eq_ignore_ascii_case("native") {
            return true;
        }
    }
    !entry_env.is_some_and(|v| !v.is_empty())
}

/// Returns `true` when `McpHub client` should run the built-in native Rust client (default).
/// Set `MCPHUB_CLIENT=node` to fall back to the legacy Node client.
pub fn is_native_requested() -> bool {
    let client_env = std::env::var("MCPHUB_CLIENT").ok();
    let entry_env = std::env::var("MCPHUB_CLIENT_ENTRY").ok();
    should_use_native(client_env.as_deref(), entry_env.as_deref())
}

fn log_line(message: &str) {
    eprintln!("[McpHub client] {message}");
}

/// Synchronous entry point called from `main.rs` before constructing the multi-threaded Tokio
/// runtime. Builds a dedicated single-threaded Tokio runtime to keep per-conversation RSS minimal.
pub fn run() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("[McpHub client] cannot start async runtime: {err}");
            return 1;
        }
    };
    match runtime.block_on(run_async()) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("[McpHub client] {err}");
            1
        }
    }
}

async fn run_async() -> Result<(), String> {
    let instance_name = std::env::var("MCPHUB_INSTANCE")
        .ok()
        .filter(|s| !s.is_empty());
    if let Some(ref name) = instance_name {
        if !is_valid_instance_name(name) || name.starts_with("tenant") {
            return Err(format!(
                "MCPHUB_INSTANCE=\"{name}\" is invalid: use 1 to 32 lowercase letters, digits or dashes, not starting with \"tenant\"."
            ));
        }
        if std::env::var("MCPHUB_PORT")
            .ok()
            .filter(|s| !s.is_empty())
            .is_none()
        {
            return Err(
                "MCPHUB_PORT is required with MCPHUB_INSTANCE (each instance has its own port)."
                    .to_string(),
            );
        }
    }

    let answer_before_ms = parse_answer_before_ms()?;
    let default_result_max_chars = parse_default_result_max_chars()?;
    let call_timeout_ms = std::env::var("MCPHUB_CALL_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(600_000);
    let daemon_retry_ms = std::env::var("MCPHUB_DAEMON_RETRY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(60_000);

    let home_dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let hub_dir = match std::env::var("MCPHUB_HOME").ok().filter(|s| !s.is_empty()) {
        Some(custom) => PathBuf::from(custom),
        None => match instance_name {
            Some(ref name) => home_dir.join(format!(".McpHub-{name}")),
            None => home_dir.join(".McpHub"),
        },
    };
    let projects_path = std::env::var("MCPHUB_PROJECTS")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hub_dir.join("projects.json"));
    let tenants_dir = hub_dir.join("tenants");
    let usage_path = hub_dir.join("client-usage-stats.json");
    let schema_cache_path = hub_dir.join("schema-cache.json");
    let auth_token_path = hub_dir.join("auth-token");
    let hub_config_path = hub_dir.join("config.json");
    let agents_directory = resolve_agents_directory(&hub_dir, &home_dir);

    let port = std::env::var("MCPHUB_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(24680);
    let base_url = std::env::var("MCPHUB_DAEMON_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));

    let binary_path = std::env::var("MCPHUB_BINARY")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap_or_else(|_| PathBuf::from("McpHub")));

    let instance_env: Vec<(String, String)> = [
        "MCPHUB_INSTANCE",
        "MCPHUB_PORT",
        "MCPHUB_HOME",
        "MCPHUB_VAULT_SERVICE",
    ]
    .iter()
    .filter_map(|&k| {
        std::env::var(k)
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| (k.to_string(), v))
    })
    .collect();

    let session_id = generate_session_id();

    let mut projects_state =
        ProjectsState::new(projects_path, hub_config_path.clone(), tenants_dir);
    projects_state.refresh()?;
    let mut schema_cache_reader = SchemaCacheReader::new(schema_cache_path);
    let mut usage_tracker = UsageTracker::new(usage_path, session_id.clone());

    let routing_entries = read_routing_entries(
        &hub_config_path,
        &projects_state,
        &usage_tracker,
        &mut schema_cache_reader,
    );

    let base_tools = build_base_tools(&hub_config_path, &home_dir);
    let hub_catalog = measure_hub_catalog(&base_tools, &routing_entries);
    usage_tracker.set_hub_catalog(hub_catalog);

    let target = DaemonTarget {
        base_url,
        auth_token: None,
        auth_token_path: Some(auth_token_path),
        session_id: session_id.clone(),
        binary_path,
        hub_dir,
        instance_env,
        call_timeout: Duration::from_millis(call_timeout_ms),
        daemon_retry_interval: Duration::from_millis(daemon_retry_ms),
    };
    let bridge = Arc::new(DaemonBridge::new(target));
    let projects = Arc::new(Mutex::new(projects_state));
    let usage = Arc::new(Mutex::new(usage_tracker));
    let schema_cache = Arc::new(Mutex::new(schema_cache_reader));

    let log_cb: LogFn = Arc::new(log_line);
    let serve_own_skills = read_serve_skills_setting(&hub_config_path, &log_line)?;
    let relay_server_skills = read_relays_server_skills(&hub_config_path);
    let skills = if serve_own_skills || relay_server_skills {
        let relay: Option<Arc<dyn ServerSkillsRelay>> = if relay_server_skills {
            Some(Arc::new(DaemonServerSkillsRelay {
                bridge: Arc::clone(&bridge),
                projects: Arc::clone(&projects),
            }))
        } else {
            None
        };
        Some(AgentSkillsCatalog::start(
            agents_directory.clone(),
            serve_own_skills,
            relay,
            log_cb,
        ))
    } else {
        None
    };

    let allow_modern = skills.is_some();

    let ctx = Arc::new(ClientContext {
        hub_config_path,
        agents_directory,
        home_directory: home_dir,
        session_id,
        routing_entries,
        bridge: Arc::clone(&bridge),
        projects,
        usage: Arc::clone(&usage),
        schema_cache,
        results: Arc::new(Mutex::new(ResultStore::new(default_result_max_chars))),
        pending: Arc::new(PendingCallStore::new(answer_before_ms)),
        skills,
        base_tools,
        hub_catalog,
    });

    let usage_bg = Arc::clone(&usage);
    let flush_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(USAGE_FLUSH_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            let mut guard = usage_bg.lock().unwrap_or_else(|e| e.into_inner());
            guard.flush();
        }
    });

    let server = NativeClientServer::new(ctx);
    let (stdin, stdout) = stdio();
    let transport =
        ProtocolGateTransport::new(AsyncRwTransport::new_server(stdin, stdout), allow_modern);
    let running = server
        .serve(transport)
        .await
        .map_err(|err| format!("failed to start native MCP client: {err}"))?;
    let _ = running.waiting().await;

    flush_task.abort();
    {
        let mut guard = usage.lock().unwrap_or_else(|e| e.into_inner());
        guard.flush();
    }
    bridge.shutdown().await;
    Ok(())
}

fn read_routing_entries(
    hub_config_path: &Path,
    projects: &ProjectsState,
    usage: &UsageTracker,
    schema_cache: &mut SchemaCacheReader,
) -> Vec<RoutingServer> {
    let text = match std::fs::read_to_string(hub_config_path) {
        Ok(t) => t,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            log_line(&format!("routing table: left out, {err}"));
            return Vec::new();
        }
    };
    let config: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(err) => {
            log_line(&format!("routing table: left out, {err}"));
            return Vec::new();
        }
    };
    let cwd = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .to_string_lossy()
        .into_owned();
    let project_config = match projects.resolve_project(None, Some(&cwd), &cwd) {
        Ok(res) => res.map(|(_, cfg)| cfg),
        Err(err) => {
            log_line(&format!("routing table: left out, {err}"));
            return Vec::new();
        }
    };
    let calls = normalize_server_calls(usage.read_calls_by_server());
    let empty_schemas = HashMap::new();
    let schemas = match schema_cache.read_servers() {
        Ok(s) => s,
        Err(_) => &empty_schemas,
    };
    let tool_names_map: HashMap<String, Vec<String>> = schemas
        .iter()
        .map(|(srv, tools)| {
            let names = tools.iter().map(|t| t.name.clone()).collect();
            (srv.clone(), names)
        })
        .collect();

    routing_servers(
        Some(&config),
        |srv| projects.is_server_visible(project_config, srv, Some(&cwd), &cwd),
        |srv| *calls.get(&server_key(srv)).unwrap_or(&0),
        |srv| tool_names_map.get(srv).cloned().unwrap_or_default(),
    )
}

fn is_valid_instance_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 32 {
        return false;
    }
    let bytes = name.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn parse_answer_before_ms() -> Result<u64, String> {
    let Ok(raw) = std::env::var("MCPHUB_ANSWER_BEFORE_MS") else {
        return Ok(50_000);
    };
    match raw.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 100.0 => Ok(n.round() as u64),
        _ => Err(format!(
            "Invalid MCPHUB_ANSWER_BEFORE_MS \"{raw}\": expected a number of milliseconds, 100 or more."
        )),
    }
}

fn parse_default_result_max_chars() -> Result<usize, String> {
    let Ok(raw) = std::env::var("MCPHUB_RESULT_MAX_CHARS") else {
        return Ok(shaping::DEFAULT_RESULT_MAX_CHARS);
    };
    match raw.parse::<usize>() {
        Ok(n) if n >= 1_000 => Ok(n),
        _ => Err(format!(
            "MCPHUB_RESULT_MAX_CHARS=\"{raw}\" is invalid: use an integer of at least 1000."
        )),
    }
}

fn format_uuid_v4_from_hex(hex: &str) -> String {
    let mut chars: Vec<char> = hex
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .take(32)
        .collect();
    while chars.len() < 32 {
        chars.push('0');
    }
    // RFC 4122 version 4 and variant 10xx bits.
    chars[12] = '4';
    chars[16] = match chars[16] {
        '0'..='3' => '8',
        '4'..='7' => '9',
        '8'..='b' => 'a',
        _ => 'b',
    };
    let s: String = chars.into_iter().collect();
    format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

fn generate_session_id() -> String {
    match crate::http_guard::random_token() {
        Some(tok) => {
            let hex = tok.strip_prefix("mcphub_").unwrap_or(&tok);
            format_uuid_v4_from_hex(hex)
        }
        None => {
            log_line("random_token() failed, falling back to timestamp-based session id");
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let fallback_hex = format!("{:08x}{:024x}", std::process::id(), nanos);
            format_uuid_v4_from_hex(&fallback_hex)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_use_native;

    #[test]
    fn native_client_is_default_with_node_escape_hatch() {
        assert!(should_use_native(None, None));
        assert!(should_use_native(Some(""), None));
        assert!(should_use_native(Some("native"), None));
        assert!(should_use_native(Some("NATIVE"), Some("/tmp/index.js")));
        assert!(!should_use_native(Some("node"), None));
        assert!(!should_use_native(Some(" NODE "), None));
        assert!(!should_use_native(None, Some("/tmp/index.js")));
    }
}
