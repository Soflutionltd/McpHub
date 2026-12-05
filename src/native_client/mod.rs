//! Native Rust MCP client (`MCPHUB_CLIENT=native McpHub client`).
//!
//! Runs on a dedicated single-threaded Tokio runtime (`new_current_thread`) so every agent
//! conversation keeps memory overhead minimal compared to a multi-threaded runtime or Node/V8.

#[cfg(test)]
pub mod ordered_json;
#[cfg(test)]
pub mod routing;
pub mod server;
#[cfg(test)]
pub mod shaping;
#[cfg(test)]
pub mod tokens;
pub mod transport;
#[cfg(test)]
pub mod utf16;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mcp_hub::instance;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::ServiceExt;

use server::{NativeClientServer, ProtocolGateTransport};
use transport::{DaemonBridge, DaemonTarget};

/// Entrypoint for `McpHub client` when `MCPHUB_CLIENT=native`.
///
/// Builds its own single-threaded Tokio runtime so calling this from synchronous `fn main()`
/// spawns zero worker thread pool overhead.
pub fn run() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("[McpHub][client] cannot start async runtime: {err}");
            return 1;
        }
    };

    runtime.block_on(run_async())
}

async fn run_async() -> i32 {
    let hub_dir = instance::hub_dir();
    let base_url = resolve_daemon_url();
    let auth_token = read_auth_token(&hub_dir);
    let binary_path = resolve_binary_path();
    let session_id = generate_session_id();
    let serve_skills = resolve_serve_skills(&hub_dir);

    let bridge = Arc::new(DaemonBridge::new(DaemonTarget {
        base_url,
        auth_token,
        session_id,
        binary_path,
        hub_dir,
    }));

    let (stdin, stdout) = rmcp::transport::stdio();
    let stdio_transport = AsyncRwTransport::new_server(stdin, stdout);
    let gated_transport = ProtocolGateTransport::new(stdio_transport, serve_skills);
    let handler = NativeClientServer::new(bridge.clone(), serve_skills);

    let running = match handler.serve(gated_transport).await {
        Ok(service) => service,
        Err(err) => {
            // EOF before initialize is a normal shutdown when an agent closes the pipe.
            let msg = err.to_string();
            if !msg.contains("connection closed") && !msg.contains("UnexpectedEof") {
                eprintln!("[McpHub][client] MCP initialize failed: {msg}");
            }
            bridge.shutdown().await;
            return 0;
        }
    };

    let ct = running.cancellation_token();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        ct.cancel();
    });

    let _ = running.waiting().await;
    bridge.shutdown().await;
    0
}

fn resolve_daemon_url() -> String {
    if let Ok(explicit) = std::env::var("MCPHUB_DAEMON_URL") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return trimmed.trim_end_matches('/').to_string();
        }
    }
    format!("http://127.0.0.1:{}", instance::port())
}

fn read_auth_token(hub_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(hub_dir.join("auth-token")).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn resolve_binary_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os("MCPHUB_BINARY").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    std::env::current_exe().unwrap_or_else(|_| {
        if cfg!(windows) {
            PathBuf::from("McpHub.exe")
        } else {
            PathBuf::from("McpHub")
        }
    })
}

/// Generates a random session identifier formatted as UUID v4 without extra crate dependencies.
fn generate_session_id() -> String {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = Sha256::new();
    match crate::http_guard::random_token() {
        Some(token) => hasher.update(token.as_bytes()),
        None => {
            #[cfg(unix)]
            eprintln!(
                "[McpHub][client] warning: OS CSPRNG (/dev/urandom) unavailable for session id; falling back to timestamp+pid entropy"
            );
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let mut bytes: [u8; 16] = hasher.finalize()[..16].try_into().unwrap_or([0u8; 16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 1
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Resolves whether MCP Skills (2026-07-28) are enabled, matching `client/skills.js` precedence:
/// `MCPHUB_SERVE_SKILLS` overrides `settings.agents.serveSkills` in `<hub_dir>/config.json`.
/// Malformed config is reported on stderr instead of silently treated as disabled.
fn resolve_serve_skills(hub_dir: &Path) -> bool {
    if let Ok(env_val) = std::env::var("MCPHUB_SERVE_SKILLS") {
        let normalized = env_val.trim().to_ascii_lowercase();
        if matches!(normalized.as_str(), "1" | "true" | "yes") {
            return true;
        }
        if matches!(normalized.as_str(), "0" | "false" | "no") {
            return false;
        }
    }
    let config_path = hub_dir.join("config.json");
    let raw = match std::fs::read_to_string(&config_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(err) => {
            eprintln!(
                "[McpHub] skills: not served, cannot read {}: {err}",
                config_path.display()
            );
            return false;
        }
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => {
            eprintln!(
                "[McpHub] skills: not served, {} is not valid JSON",
                config_path.display()
            );
            return false;
        }
    };
    let Some(setting) = parsed
        .get("settings")
        .and_then(|s| s.get("agents"))
        .and_then(|a| a.get("serveSkills"))
    else {
        return false;
    };
    match setting.as_bool() {
        Some(flag) => flag,
        None => {
            eprintln!(
                "[McpHub] skills: not served, settings.agents.serveSkills in {} must be true or false",
                config_path.display()
            );
            false
        }
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(ref mut s) = sighup {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Returns true when the caller explicitly requested the native client via `MCPHUB_CLIENT=native`.
pub fn is_native_requested() -> bool {
    std::env::var("MCPHUB_CLIENT")
        .map(|val| val.trim().eq_ignore_ascii_case("native"))
        .unwrap_or(false)
}
