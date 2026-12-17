//! Daemon transport layer for the native Rust MCP client.
//!
//! Connects to the running `McpHub` daemon over legacy MCP SSE (`GET /sse` + `POST /message`)
//! using `reqwest 0.12` (already in the workspace, no duplicate HTTP stack). If the daemon is not
//! reachable, transparently falls back to spawning `McpHub stdio` via `rmcp::TokioChildProcess`
//! (cross-platform on macOS, Linux, and Windows).

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    ProtocolVersion,
};
use rmcp::service::{RoleClient, RunningService, RxJsonRpcMessage, ServiceError, TxJsonRpcMessage};
use rmcp::transport::{TokioChildProcess, Transport};
use rmcp::{ErrorData, ServiceExt};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, Mutex};

const DAEMON_PROBE_TIMEOUT_MS: u64 = 1_500;
const CONNECTION_CLOSED_WIRE_CODE: i32 = -32000;

/// Configuration needed by `DaemonBridge` to reach the daemon over SSE or spawn `McpHub stdio`.
#[derive(Debug, Clone)]
pub struct DaemonTarget {
    /// Base HTTP URL of the daemon, e.g. `http://127.0.0.1:24680`.
    pub base_url: String,
    /// Optional static Bearer token (used in unit tests).
    pub auth_token: Option<String>,
    /// Path to `<hub_dir>/auth-token` (read dynamically when `auth_token` is `None`).
    pub auth_token_path: Option<PathBuf>,
    /// Stable conversation/session identifier passed on `GET /sse?session=<id>`.
    pub session_id: String,
    /// Path to the `McpHub` executable used for the `stdio` fallback.
    pub binary_path: PathBuf,
    /// Optional `MCPHUB_HOME` override propagated to the stdio fallback child.
    pub hub_dir: PathBuf,
    /// Instance environment variables forwarded to the stdio fallback child.
    pub instance_env: Vec<(String, String)>,
    /// Per-call timeout on child tool calls (default 600 s).
    pub call_timeout: Duration,
    /// Interval before re-probing the daemon while running on stdio fallback (default 60 s).
    pub daemon_retry_interval: Duration,
}

/// Capabilities discovered once per daemon connection from the daemon's `tools/list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DaemonCapabilities {
    pub enforces_run_policy: bool,
    pub refuses_run_arguments: bool,
    pub enforces_tenants: bool,
}

/// Structured failure returned by `DaemonBridge::call_hub_tool`.
#[derive(Debug)]
pub enum HubCallError {
    /// JSON-RPC error returned by the hub (unknown tool/server, invalid args, guard block, etc.).
    Protocol(ErrorData),
    /// Request was already sent to the hub, then the transport closed or timed out.
    UnknownOutcome(String),
    /// Transport or connection failure before the request reached the hub.
    Transport(String),
}

impl HubCallError {
    pub fn status(&self) -> String {
        match self {
            Self::Protocol(err) => err
                .data
                .as_ref()
                .and_then(|d| d.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_string(),
            Self::UnknownOutcome(_) => "unknown_outcome".to_string(),
            Self::Transport(_) => "error".to_string(),
        }
    }
}

impl fmt::Display for HubCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(err) => write!(f, "MCP error {}: {}", err.code.0, err.message),
            Self::UnknownOutcome(msg) => write!(f, "{msg}"),
            Self::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

/// Errors produced by `SseDaemonTransport`.
#[derive(Debug)]
pub enum SseError {
    /// Failed to establish or read the SSE event stream.
    Connect(String),
    /// Daemon returned HTTP 404 on `POST /message?sessionId=...` (session expired before reaching hub).
    SessionExpired,
    /// Daemon returned a non-2xx HTTP status on `POST /message`.
    HttpStatus { status: u16, body: String },
    /// Network or serialization failure while sending a JSON-RPC frame.
    Send(String),
}

impl fmt::Display for SseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(msg) => write!(f, "SSE connect error: {msg}"),
            Self::SessionExpired => write!(f, "SSE session expired (HTTP 404)"),
            Self::HttpStatus { status, body } => {
                write!(f, "daemon POST returned HTTP {status}: {body}")
            }
            Self::Send(msg) => write!(f, "SSE send error: {msg}"),
        }
    }
}

impl std::error::Error for SseError {}

/// Legacy MCP SSE client transport (`GET /sse` + `POST /message`) implementing `rmcp::Transport<RoleClient>`.
pub struct SseDaemonTransport {
    http: reqwest::Client,
    post_url: String,
    reuse_post: bool,
    auth_token: Option<String>,
    incoming_rx: mpsc::Receiver<RxJsonRpcMessage<RoleClient>>,
    reader_task: Option<tokio::task::JoinHandle<()>>,
}

impl SseDaemonTransport {
    /// Connects to `<base_url>/sse?session=<session_id>` and waits for the initial `event: endpoint`.
    pub async fn connect(
        base_url: &str,
        session_id: &str,
        auth_token: Option<&str>,
        connect_timeout: Duration,
    ) -> Result<Self, SseError> {
        let http = reqwest::Client::builder()
            // Retire idle POST sockets before the local server's ten-second deadline.
            .pool_idle_timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(4)
            .connect_timeout(connect_timeout)
            .build()
            .map_err(|err| SseError::Connect(err.to_string()))?;

        let trimmed_base = base_url.trim_end_matches('/');
        let sse_url = format!("{trimmed_base}/sse?session={session_id}");
        let mut req = http
            .get(&sse_url)
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(token) = auth_token {
            req = req.bearer_auth(token);
        }

        let local = auth_token.is_some()
            && reqwest::Url::parse(base_url)
                .is_ok_and(|url| matches!(url.host_str(), Some("127.0.0.1" | "[::1]")));
        if local {
            req = req.header(
                crate::budget::HEADER,
                serde_json::json!(crate::budget::launch_bindings(Some(session_id))).to_string(),
            );
        }
        let response = tokio::time::timeout(connect_timeout, req.send())
            .await
            .map_err(|_| SseError::Connect(format!("timeout connecting to {sse_url}")))?
            .map_err(|err| SseError::Connect(err.to_string()))?;

        if !response.status().is_success() {
            return Err(SseError::Connect(format!(
                "GET {sse_url} returned HTTP {}",
                response.status().as_u16()
            )));
        }

        let (endpoint_tx, endpoint_rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
        let (incoming_tx, incoming_rx) = mpsc::channel::<RxJsonRpcMessage<RoleClient>>(64);

        let reader_task = tokio::spawn(drive_sse_stream(response, endpoint_tx, incoming_tx));

        let endpoint_rel = tokio::time::timeout(connect_timeout, endpoint_rx)
            .await
            .map_err(|_| SseError::Connect("timeout waiting for SSE endpoint event".into()))?
            .map_err(|_| SseError::Connect("SSE stream closed before endpoint event".into()))?
            .map_err(SseError::Connect)?;

        let post_url = resolve_endpoint_url(trimmed_base, &endpoint_rel);

        Ok(Self {
            http,
            reuse_post: local && endpoint_rel.starts_with("/message?sessionId="),
            post_url,
            auth_token: auth_token.map(ToOwned::to_owned),
            incoming_rx,
            reader_task: Some(reader_task),
        })
    }
}

impl Drop for SseDaemonTransport {
    fn drop(&mut self) {
        if let Some(handle) = self.reader_task.take() {
            handle.abort();
        }
    }
}

impl Transport<RoleClient> for SseDaemonTransport {
    type Error = SseError;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let http = self.http.clone();
        let url = self.post_url.clone();
        let reuse_post = self.reuse_post;
        let auth_token = self.auth_token.clone();
        async move {
            let body =
                serde_json::to_string(&item).map_err(|err| SseError::Send(err.to_string()))?;
            let mut req = http
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
            if reuse_post {
                req = req.header(crate::sse::REUSE_HEADER, "1");
            }
            if let Some(token) = auth_token.as_deref() {
                req = req.bearer_auth(token);
            }
            let response = req
                .send()
                .await
                .map_err(|err| SseError::Send(err.to_string()))?;
            let status = response.status();
            if status.is_success() {
                return Ok(());
            }
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(SseError::SessionExpired);
            }
            let text = response.text().await.unwrap_or_default();
            Err(SseError::HttpStatus {
                status: status.as_u16(),
                body: text,
            })
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.incoming_rx.recv()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        if let Some(handle) = self.reader_task.take() {
            handle.abort();
        }
        std::future::ready(Ok(()))
    }
}

/// Resolves an SSE `event: endpoint` payload (relative path or full URL) against `base_url`.
fn resolve_endpoint_url(base_url: &str, endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    let clean_base = base_url.trim_end_matches('/');
    if trimmed.starts_with('/') {
        format!("{clean_base}{trimmed}")
    } else {
        format!("{clean_base}/{trimmed}")
    }
}

/// Minimal WHATWG Server-Sent Events parser.
struct SseParser {
    buffer: String,
    event_type: Option<String>,
    payload: Option<String>,
}

impl SseParser {
    fn new() -> Self {
        Self {
            buffer: String::new(),
            event_type: None,
            payload: None,
        }
    }

    /// Scan only new bytes. A large data line can span dozens of HTTP chunks.
    fn push(&mut self, chunk: &str) -> Vec<(String, String)> {
        let mut events = Vec::new();
        for part in chunk.split_inclusive('\n') {
            let Some(tail) = part.strip_suffix('\n') else {
                self.buffer.push_str(part);
                break;
            };
            let line = if self.buffer.is_empty() {
                tail
            } else {
                self.buffer.push_str(tail);
                &self.buffer
            };
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() {
                let kind = self.event_type.take();
                if let Some(payload) = self.payload.take() {
                    events.push((kind.unwrap_or_else(|| "message".to_string()), payload));
                }
            } else {
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => self.event_type = Some(value.to_owned()),
                    "data" => match &mut self.payload {
                        Some(payload) => {
                            payload.push('\n');
                            payload.push_str(value);
                        }
                        None => self.payload = Some(value.to_owned()),
                    },
                    _ => {}
                }
            }
            self.buffer.clear();
        }
        events
    }

    /// Keep only a partial UTF-8 code point between reads. Never repair corrupt JSON.
    fn feed(
        &mut self,
        pending: &mut Vec<u8>,
        chunk: &[u8],
    ) -> Result<Vec<(String, String)>, std::str::Utf8Error> {
        if pending.is_empty() {
            if let Ok(text) = std::str::from_utf8(chunk) {
                return Ok(self.push(text));
            }
        }
        pending.extend_from_slice(chunk);
        let valid = match std::str::from_utf8(pending) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => {
                std::str::from_utf8(&pending[..error.valid_up_to()])?
            }
            Err(error) => return Err(error),
        };
        let events = self.push(valid);
        pending.drain(..valid.len());
        Ok(events)
    }
}

async fn drive_sse_stream(
    mut response: reqwest::Response,
    endpoint_tx: tokio::sync::oneshot::Sender<Result<String, String>>,
    incoming_tx: mpsc::Sender<RxJsonRpcMessage<RoleClient>>,
) {
    let mut endpoint_tx = Some(endpoint_tx);
    let mut parser = SseParser::new();
    let mut pending_bytes: Vec<u8> = Vec::new();

    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let events = match parser.feed(&mut pending_bytes, &chunk) {
                    Ok(events) => events,
                    Err(error) => {
                        if let Some(tx) = endpoint_tx.take() {
                            let _ = tx.send(Err(error.to_string()));
                        }
                        eprintln!("[McpHub client] invalid UTF-8 in SSE stream: {error}");
                        return;
                    }
                };
                for (event_type, data) in events {
                    if event_type == "endpoint" {
                        if let Some(tx) = endpoint_tx.take() {
                            let _ = tx.send(Ok(data));
                        }
                    } else if event_type == "message" {
                        match serde_json::from_str::<RxJsonRpcMessage<RoleClient>>(&data) {
                            Ok(mut message) => {
                                preserve_error_input_schema_order(&data, &mut message);
                                if incoming_tx.send(message).await.is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                eprintln!(
                                    "[McpHub client] ignoring malformed SSE JSON-RPC frame: {err}"
                                );
                            }
                        }
                    }
                }
            }
            Ok(None) => {
                if let Some(tx) = endpoint_tx.take() {
                    let _ = tx.send(Err("SSE stream ended before endpoint event".into()));
                }
                return;
            }
            Err(err) => {
                if let Some(tx) = endpoint_tx.take() {
                    let _ = tx.send(Err(err.to_string()));
                }
                return;
            }
        }
    }
}

/// Preserves the exact wire key order of `error.data.inputSchema` from an SSE JSON-RPC error
/// frame before `serde_json::Value` alphabetizes object keys.
fn preserve_error_input_schema_order(raw: &str, message: &mut RxJsonRpcMessage<RoleClient>) {
    let rmcp::model::JsonRpcMessage::Error(err_msg) = message else {
        return;
    };
    let Some(Value::Object(ref mut data_obj)) = err_msg.error.data else {
        return;
    };
    if !data_obj.contains_key("inputSchema") {
        return;
    }
    if let Ok(ordered) = super::ordered_json::OrderedValue::parse(raw) {
        if let Some(schema) = ordered
            .get("error")
            .and_then(|e| e.get("data"))
            .and_then(|d| d.get("inputSchema"))
        {
            data_obj.insert(
                "__orderedInputSchema".to_string(),
                Value::String(schema.to_json_string()),
            );
        }
    }
}

/// Active transport mode used by `DaemonBridge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeMode {
    Sse,
    StdioFallback,
}

impl BridgeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sse => "daemon",
            Self::StdioFallback => "stdio",
        }
    }
}

struct ActiveDaemon {
    mode: BridgeMode,
    service: RunningService<RoleClient, ClientConfig>,
    capabilities: Option<DaemonCapabilities>,
}

/// Manages the client connection to the McpHub daemon (SSE primary, `McpHub stdio` fallback).
pub struct DaemonBridge {
    target: DaemonTarget,
    http: reqwest::Client,
    connect_timeout: Duration,
    allow_stdio_fallback: bool,
    active: Mutex<Option<ActiveDaemon>>,
    in_flight: AtomicUsize,
    last_daemon_probe: Mutex<Option<Instant>>,
}

impl DaemonBridge {
    pub fn new(target: DaemonTarget) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(DAEMON_PROBE_TIMEOUT_MS))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            target,
            http,
            connect_timeout: Duration::from_secs(3),
            allow_stdio_fallback: true,
            active: Mutex::new(None),
            in_flight: AtomicUsize::new(0),
            last_daemon_probe: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn with_stdio_fallback(mut self, enabled: bool) -> Self {
        self.allow_stdio_fallback = enabled;
        self
    }

    /// Returns the currently active transport label (`"daemon"`, `"stdio"`, or `"not connected"`).
    pub async fn transport_label(&self) -> &'static str {
        self.active
            .lock()
            .await
            .as_ref()
            .filter(|a| !a.service.is_closed())
            .map(|a| a.mode.as_str())
            .unwrap_or("not connected")
    }

    fn read_auth_token(&self) -> Option<String> {
        if let Some(ref token) = self.target.auth_token {
            return Some(token.clone());
        }
        let path = self.target.auth_token_path.as_deref()?;
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Probes `<base_url>/api/servers` with the Bearer token (1.5 s timeout).
    pub async fn daemon_reachable(&self) -> bool {
        let url = format!("{}/api/servers", self.target.base_url.trim_end_matches('/'));
        let mut req = self.http.get(&url);
        if let Some(token) = self.read_auth_token() {
            req = req.bearer_auth(token);
        }
        matches!(
            tokio::time::timeout(Duration::from_millis(DAEMON_PROBE_TIMEOUT_MS), req.send()).await,
            Ok(Ok(resp)) if resp.status().is_success()
        )
    }

    /// Fetches JSON from a daemon HTTP endpoint (used for `/api/server-skills` and file reads).
    pub async fn daemon_json(&self, path: &str, timeout: Duration) -> Result<Value, String> {
        let base = self.target.base_url.trim_end_matches('/');
        let url = if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        };
        let mut req = self.http.get(&url);
        if let Some(token) = self.read_auth_token() {
            req = req.bearer_auth(token);
        }
        let response = tokio::time::timeout(timeout, req.send())
            .await
            .map_err(|_| format!("timeout fetching {path}"))?
            .map_err(|err| err.to_string())?;
        let status = response.status();
        let payload: Value = response.json().await.unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            let msg = payload
                .get("error")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("McpHub returned HTTP {} for {path}", status.as_u16()));
            return Err(msg);
        }
        Ok(payload)
    }

    /// Reads redacted daemon health from `GET /api/servers` (matches `readDaemonStatus` in JS).
    pub async fn read_daemon_status(&self) -> Result<Value, String> {
        let url = format!("{}/api/servers", self.target.base_url.trim_end_matches('/'));
        let mut req = self.http.get(&url);
        if let Some(token) = self.read_auth_token() {
            req = req.bearer_auth(token);
        }
        let response =
            tokio::time::timeout(Duration::from_millis(DAEMON_PROBE_TIMEOUT_MS), req.send())
                .await
                .map_err(|_| "McpHub dashboard timed out.".to_string())?
                .map_err(|err| err.to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "McpHub dashboard returned HTTP {}.",
                response.status().as_u16()
            ));
        }
        let payload: Value = response.json().await.map_err(|err| err.to_string())?;
        let transport = self.transport_label().await;

        let mut servers_out = Vec::new();
        if let Some(servers) = payload.get("servers").and_then(Value::as_array) {
            for s in servers {
                let name = s.get("name").cloned().unwrap_or(Value::Null);
                let status = s.get("status").and_then(Value::as_str).unwrap_or("");
                let error_str = s.get("error").and_then(Value::as_str).unwrap_or("");
                let lower_err = error_str.to_ascii_lowercase();
                let auth = if lower_err.contains("unauthorized")
                    || lower_err.contains("authentication")
                    || lower_err.contains("oauth")
                    || lower_err.contains("token")
                {
                    "required"
                } else if status == "error" {
                    "error"
                } else {
                    "unknown"
                };
                let mut item = Map::new();
                item.insert("name".into(), name);
                if s.get("disabled").and_then(Value::as_bool) == Some(true) {
                    item.insert("disabled".into(), Value::Bool(true));
                }
                item.insert("status".into(), Value::String(status.to_string()));
                if let Some(tools) = s.get("tools") {
                    item.insert("tools".into(), tools.clone());
                }
                item.insert("auth".into(), Value::String(auth.to_string()));
                if !error_str.is_empty() {
                    item.insert("error".into(), Value::String(error_str.to_string()));
                }
                servers_out.push(Value::Object(item));
            }
        }

        let mut out = Map::new();
        out.insert("transport".into(), Value::String(transport.to_string()));
        if let Some(v) = payload.get("cacheExists") {
            out.insert("cacheExists".into(), v.clone());
        }
        if let Some(v) = payload.get("totalTools") {
            out.insert("totalTools".into(), v.clone());
        }
        if let Some(v) = payload.get("settings") {
            out.insert("settings".into(), v.clone());
        }
        out.insert(
            "securityAlerts".into(),
            payload
                .get("securityAlerts")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        );
        if let Some(unused) = payload
            .get("unusedTenantSecrets")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            out.insert("unusedTenantSecrets".into(), Value::Array(unused.clone()));
        }
        out.insert("servers".into(), Value::Array(servers_out));
        Ok(Value::Object(out))
    }

    /// Discovers (and caches per connection) whether the daemon enforces `mcphub_run` policies,
    /// `refused_args`, and tenant `_mcphub_context`.
    pub async fn daemon_capabilities(&self) -> Result<DaemonCapabilities, HubCallError> {
        {
            let guard = self.active.lock().await;
            if let Some(active) = guard.as_ref().filter(|a| !a.service.is_closed()) {
                if let Some(caps) = active.capabilities {
                    return Ok(caps);
                }
            }
        }
        let peer = self
            .ensure_connected()
            .await
            .map_err(HubCallError::Transport)?;
        let listed = peer
            .list_tools(None)
            .await
            .map_err(|err| HubCallError::Transport(err.to_string()))?;
        let mut caps = DaemonCapabilities::default();
        for tool in &listed.tools {
            if tool.name == "mcphub_run" {
                let policy = tool
                    .input_schema
                    .get("properties")
                    .and_then(|p| p.get("policy"));
                caps.enforces_run_policy = policy.is_some();
                caps.refuses_run_arguments = policy
                    .and_then(|p| p.get("properties"))
                    .and_then(|p| p.get("refused_args"))
                    .is_some();
            } else if tool.name == "mcphub_call" {
                caps.enforces_tenants = tool
                    .input_schema
                    .get("properties")
                    .and_then(|p| p.get("_mcphub_context"))
                    .is_some();
            }
        }
        let mut guard = self.active.lock().await;
        if let Some(active) = guard.as_mut() {
            active.capabilities = Some(caps);
        }
        Ok(caps)
    }

    /// Calls a hub tool (`mcphub_call`, `mcphub_search`, `mcphub_run`) with exact Node client
    /// retry / unknown-outcome semantics:
    /// - JSON-RPC protocol errors (except `-32000`) are returned immediately without retry.
    /// - Never-reached-hub errors (404 / connection refused / not connected) reconnect & retry once.
    /// - Mid-flight drops or timeouts retry ONLY if `replay_safe` is true; otherwise return
    ///   `HubCallError::UnknownOutcome` (`status: "unknown_outcome"`).
    pub async fn call_hub_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        replay_safe: bool,
    ) -> Result<CallToolResult, HubCallError> {
        self.leave_stdio_fallback().await;
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let result = self
            .call_hub_tool_once(name, arguments, replay_safe, true)
            .await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }

    async fn call_hub_tool_once(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        replay_safe: bool,
        retry: bool,
    ) -> Result<CallToolResult, HubCallError> {
        let peer = match self.ensure_connected().await {
            Ok(peer) => peer,
            Err(err) => {
                if retry {
                    self.drop_connection().await;
                    return Box::pin(self.call_hub_tool_once(name, arguments, replay_safe, false))
                        .await;
                }
                return Err(HubCallError::Transport(err));
            }
        };

        let params = CallToolRequestParams::new(name.to_string()).with_arguments(arguments.clone());
        let call_fut = peer.call_tool(params);
        let outcome = tokio::time::timeout(self.target.call_timeout, call_fut).await;
        match outcome {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(ServiceError::McpError(err))) if err.code.0 != CONNECTION_CLOSED_WIRE_CODE => {
                Err(HubCallError::Protocol(err))
            }
            Ok(Err(service_err)) => {
                let never_reached = request_never_reached_hub(&service_err);
                self.drop_connection().await;
                if retry && (replay_safe || never_reached) {
                    return Box::pin(self.call_hub_tool_once(name, arguments, replay_safe, false))
                        .await;
                }
                if never_reached {
                    Err(HubCallError::Transport(service_err.to_string()))
                } else {
                    Err(HubCallError::UnknownOutcome(unknown_outcome_message(
                        name,
                        &service_err.to_string(),
                    )))
                }
            }
            Err(_) => {
                // Request timed out after being sent to the hub.
                self.drop_connection().await;
                if retry && replay_safe {
                    return Box::pin(self.call_hub_tool_once(name, arguments, replay_safe, false))
                        .await;
                }
                Err(HubCallError::UnknownOutcome(unknown_outcome_message(
                    name,
                    "request timed out",
                )))
            }
        }
    }

    async fn leave_stdio_fallback(&self) {
        if self.in_flight.load(Ordering::SeqCst) > 0 {
            return;
        }
        let is_stdio = self
            .active
            .lock()
            .await
            .as_ref()
            .is_some_and(|a| a.mode == BridgeMode::StdioFallback && !a.service.is_closed());
        if !is_stdio {
            return;
        }
        let should_probe = {
            let mut last = self.last_daemon_probe.lock().await;
            let ready = last
                .map(|t| t.elapsed() >= self.target.daemon_retry_interval)
                .unwrap_or(true);
            if ready {
                *last = Some(Instant::now());
            }
            ready
        };
        if !should_probe {
            return;
        }
        if !self.daemon_reachable().await {
            return;
        }
        if self.in_flight.load(Ordering::SeqCst) > 0 {
            return;
        }
        let still_stdio = self
            .active
            .lock()
            .await
            .as_ref()
            .is_some_and(|a| a.mode == BridgeMode::StdioFallback);
        if still_stdio {
            self.drop_connection().await;
        }
    }

    /// Closes any active daemon connection cleanly.
    pub async fn shutdown(&self) {
        self.drop_connection().await;
    }

    async fn drop_connection(&self) {
        let taken = self.active.lock().await.take();
        if let Some(active) = taken {
            let _ = active.service.cancel().await;
        }
    }

    async fn ensure_connected(&self) -> Result<rmcp::service::Peer<RoleClient>, String> {
        let mut guard = self.active.lock().await;
        if let Some(existing) = guard.as_ref() {
            if !existing.service.is_closed() {
                return Ok(existing.service.peer().clone());
            }
            guard.take();
        }

        {
            let mut last = self.last_daemon_probe.lock().await;
            *last = Some(Instant::now());
        }

        let client_config = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("mcphub-client", "1.4.0"),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25);

        let token = self.read_auth_token();
        // Retry SSE once if the initial handshake hits HTTP 404 (SessionExpired), e.g. against an
        // older daemon that emits `event: endpoint` slightly before registering the session map.
        let mut last_sse_err: Option<String> = None;
        for attempt in 0..2 {
            match SseDaemonTransport::connect(
                &self.target.base_url,
                &self.target.session_id,
                token.as_deref(),
                self.connect_timeout,
            )
            .await
            {
                Ok(transport) => match client_config.clone().serve(transport).await {
                    Ok(service) => {
                        let peer = service.peer().clone();
                        *guard = Some(ActiveDaemon {
                            mode: BridgeMode::Sse,
                            service,
                            capabilities: None,
                        });
                        return Ok(peer);
                    }
                    Err(init_err) => {
                        let msg = init_err.to_string();
                        let expired = msg.contains("SSE session expired") || msg.contains("404");
                        if expired && attempt == 0 {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            continue;
                        }
                        last_sse_err = Some(format!("SSE initialize with daemon failed: {msg}"));
                        break;
                    }
                },
                Err(sse_err) => {
                    if matches!(sse_err, SseError::SessionExpired) && attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                    last_sse_err = Some(sse_err.to_string());
                    break;
                }
            }
        }

        let sse_reason = last_sse_err.unwrap_or_else(|| "SSE connection failed".to_string());
        if !self.allow_stdio_fallback {
            return Err(sse_reason);
        }

        let transport = spawn_stdio_fallback(
            &self.target.binary_path,
            &self.target.hub_dir,
            &self.target.instance_env,
            &self.target.session_id,
        )?;
        let service = client_config
            .serve(transport)
            .await
            .map_err(|err| format!("stdio fallback initialize failed: {err}"))?;
        let peer = service.peer().clone();
        *guard = Some(ActiveDaemon {
            mode: BridgeMode::StdioFallback,
            service,
            capabilities: None,
        });
        Ok(peer)
    }
}

fn request_never_reached_hub(error: &ServiceError) -> bool {
    match error {
        ServiceError::TransportSend(err) => {
            let msg = err.to_string();
            msg.contains("SSE session expired")
                || msg.contains("HTTP 404")
                || msg.contains("Connection refused")
                || msg.contains("connection refused")
                || msg.contains("Not connected")
        }
        _ => false,
    }
}

fn unknown_outcome_message(name: &str, cause: &str) -> String {
    format!(
        "[issue inconnue] {name} : la requête a été envoyée au hub mais aucune réponse n'est arrivée ({cause}). L'action a pu s'exécuter : vérifier son effet avant de relancer."
    )
}

/// Spawns `McpHub stdio` as a child process transport (cross-platform: macOS, Linux, Windows).
fn spawn_stdio_fallback(
    binary_path: &Path,
    hub_dir: &Path,
    instance_env: &[(String, String)],
    session_id: &str,
) -> Result<TokioChildProcess, String> {
    let mut command = tokio::process::Command::new(binary_path);
    command.arg("stdio");
    if std::env::var_os("MCPHUB_BUDGET_CONVERSATION").is_none() {
        command.env("MCPHUB_BUDGET_CONVERSATION", session_id);
    }
    command.env("MCPHUB_HOME", hub_dir);
    for (k, v) in instance_env {
        command.env(k, v);
    }
    TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .spawn()
        .map(|(transport, _stderr)| transport)
        .map_err(|err| {
            format!(
                "cannot spawn stdio fallback `{}`: {err}",
                binary_path.display()
            )
        })
}

/// Shared handle to a `DaemonBridge`.
pub type SharedBridge = Arc<DaemonBridge>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_endpoint_keepalive_crlf_and_multiline_data() {
        let mut parser = SseParser::new();
        let events = parser.push(
            "event: endpoint\r\ndata: /message?sessionId=abc\r\n\r\n\
             : keepalive\n\n\
             event: message\ndata: {\"a\":1,\ndata: \"b\":2}\n\n",
        );
        assert_eq!(
            events,
            vec![
                ("endpoint".to_string(), "/message?sessionId=abc".to_string()),
                ("message".to_string(), "{\"a\":1,\n\"b\":2}".to_string()),
            ]
        );
    }

    #[test]
    fn fragmented_frames_preserve_utf8_multiline_data_and_boundaries() {
        let wire = "event: message\r\ndata: café 🚀\r\ndata:\r\ndata: fin\r\n\r\ndata: next\n\n";
        for size in 1..=wire.len() {
            let mut parser = SseParser::new();
            let mut pending = Vec::new();
            let mut events = Vec::new();
            for chunk in wire.as_bytes().chunks(size) {
                events.extend(parser.feed(&mut pending, chunk).unwrap());
            }
            assert!(pending.is_empty());
            assert_eq!(
                events,
                vec![
                    ("message".to_owned(), "café 🚀\n\nfin".to_owned()),
                    ("message".to_owned(), "next".to_owned()),
                ]
            );
        }
        assert!(SseParser::new()
            .feed(&mut Vec::new(), b"data: \xff\n\n")
            .is_err());
    }

    #[test]
    fn resolve_endpoint_url_handles_relative_and_absolute_targets() {
        assert_eq!(
            resolve_endpoint_url("http://127.0.0.1:24680", "/message?sessionId=1"),
            "http://127.0.0.1:24680/message?sessionId=1"
        );
        assert_eq!(
            resolve_endpoint_url("http://127.0.0.1:24680/", "/message?sessionId=1"),
            "http://127.0.0.1:24680/message?sessionId=1"
        );
        assert_eq!(
            resolve_endpoint_url("http://127.0.0.1:24680", "http://127.0.0.1:9999/msg"),
            "http://127.0.0.1:9999/msg"
        );
    }
}
