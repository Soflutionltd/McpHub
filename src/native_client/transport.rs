//! Daemon transport layer for the native Rust MCP client.
//!
//! Connects to the running `McpHub` daemon over legacy MCP SSE (`GET /sse` + `POST /message`)
//! using `reqwest 0.12` (already in the workspace, no duplicate HTTP stack). If the daemon is not
//! reachable, transparently falls back to spawning `McpHub stdio` via `rmcp::TokioChildProcess`
//! (cross-platform on macOS, Linux, and Windows).

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion,
};
use rmcp::service::{RoleClient, RunningService, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{TokioChildProcess, Transport};
use rmcp::ServiceExt;
use tokio::sync::{mpsc, Mutex};

/// Configuration needed by `DaemonBridge` to reach the daemon over SSE or spawn `McpHub stdio`.
#[derive(Debug, Clone)]
pub struct DaemonTarget {
    /// Base HTTP URL of the daemon, e.g. `http://127.0.0.1:24680`.
    pub base_url: String,
    /// Optional Bearer token read from `<hub_dir>/auth-token`.
    pub auth_token: Option<String>,
    /// Stable conversation/session identifier passed on `GET /sse?session=<id>`.
    pub session_id: String,
    /// Path to the `McpHub` executable used for the `stdio` fallback.
    pub binary_path: PathBuf,
    /// Optional `MCPHUB_HOME` override propagated to the stdio fallback child.
    pub hub_dir: PathBuf,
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
        let auth_token = self.auth_token.clone();
        async move {
            let body =
                serde_json::to_string(&item).map_err(|err| SseError::Send(err.to_string()))?;
            let mut req = http
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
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
    data_lines: Vec<String>,
}

impl SseParser {
    fn new() -> Self {
        Self {
            buffer: String::new(),
            event_type: None,
            data_lines: Vec::new(),
        }
    }

    /// Feeds a UTF-8 chunk and returns any complete `(event_type, data)` frames parsed so far.
    fn push(&mut self, chunk: &str) -> Vec<(String, String)> {
        self.buffer.push_str(chunk);
        let mut events = Vec::new();
        while let Some(newline_pos) = self.buffer.find('\n') {
            let mut line = self.buffer[..newline_pos].to_string();
            self.buffer.drain(..=newline_pos);
            if line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() {
                if !self.data_lines.is_empty() {
                    let kind = self
                        .event_type
                        .take()
                        .unwrap_or_else(|| "message".to_string());
                    let data = self.data_lines.join("\n");
                    self.data_lines.clear();
                    events.push((kind, data));
                } else {
                    self.event_type = None;
                }
                continue;
            }
            if line.starts_with(':') {
                // SSE comment / keepalive.
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => self.event_type = Some(value.to_string()),
                "data" => self.data_lines.push(value.to_string()),
                _ => {}
            }
        }
        events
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
                pending_bytes.extend_from_slice(&chunk);
                let text = match std::str::from_utf8(&pending_bytes) {
                    Ok(valid) => {
                        let owned = valid.to_string();
                        pending_bytes.clear();
                        owned
                    }
                    Err(err) => {
                        let valid_up_to = err.valid_up_to();
                        if valid_up_to == 0 {
                            if err.error_len().is_some() {
                                // Invalid UTF-8 byte sequence: drop malformed bytes to avoid stall.
                                pending_bytes.clear();
                            }
                            continue;
                        }
                        let owned = std::str::from_utf8(&pending_bytes[..valid_up_to])
                            .unwrap_or_default()
                            .to_string();
                        pending_bytes.drain(..valid_up_to);
                        owned
                    }
                };
                for (event_type, data) in parser.push(&text) {
                    if event_type == "endpoint" {
                        if let Some(tx) = endpoint_tx.take() {
                            let _ = tx.send(Ok(data));
                        }
                    } else if event_type == "message" {
                        match serde_json::from_str::<RxJsonRpcMessage<RoleClient>>(&data) {
                            Ok(message) => {
                                if incoming_tx.send(message).await.is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                eprintln!(
                                    "[McpHub][client] ignoring malformed SSE JSON-RPC frame: {err}"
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

/// Active transport mode used by `DaemonBridge`.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeMode {
    Sse,
    StdioFallback,
}

struct ActiveDaemon {
    #[cfg(test)]
    mode: BridgeMode,
    service: RunningService<RoleClient, ClientConfig>,
}

/// Manages the client connection to the McpHub daemon (SSE primary, `McpHub stdio` fallback).
pub struct DaemonBridge {
    target: DaemonTarget,
    connect_timeout: Duration,
    allow_stdio_fallback: bool,
    active: Mutex<Option<ActiveDaemon>>,
}

impl DaemonBridge {
    pub fn new(target: DaemonTarget) -> Self {
        Self {
            target,
            connect_timeout: Duration::from_secs(3),
            allow_stdio_fallback: true,
            active: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn with_stdio_fallback(mut self, enabled: bool) -> Self {
        self.allow_stdio_fallback = enabled;
        self
    }

    /// Returns the currently active bridge mode if connected.
    #[cfg(test)]
    pub async fn mode(&self) -> Option<BridgeMode> {
        self.active.lock().await.as_ref().map(|a| a.mode)
    }

    /// Relays `tools/list` to the daemon, connecting (or reconnecting once) if needed.
    pub async fn list_tools(
        &self,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListToolsResult, String> {
        for attempt in 0..2 {
            let peer = self.ensure_connected().await?;
            match peer.list_tools(params.clone()).await {
                Ok(result) => return Ok(result),
                Err(err) => {
                    self.drop_connection().await;
                    if attempt == 1 {
                        return Err(format!("daemon tools/list failed: {err}"));
                    }
                }
            }
        }
        Err("daemon tools/list failed".to_string())
    }

    /// Relays `tools/call` to the daemon, connecting (or reconnecting once) if needed.
    pub async fn call_tool(&self, params: CallToolRequestParams) -> Result<CallToolResult, String> {
        for attempt in 0..2 {
            let peer = self.ensure_connected().await?;
            match peer.call_tool(params.clone()).await {
                Ok(result) => return Ok(result),
                Err(err) => {
                    self.drop_connection().await;
                    if attempt == 1 {
                        return Err(format!("daemon tools/call failed: {err}"));
                    }
                }
            }
        }
        Err("daemon tools/call failed".to_string())
    }

    /// Closes any active daemon connection cleanly.
    pub async fn shutdown(&self) {
        let taken = self.active.lock().await.take();
        if let Some(active) = taken {
            let _ = active.service.cancel().await;
        }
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

        let client_config = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("mcphub-client", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25);

        // Retry SSE once if the initial handshake hits HTTP 404 (SessionExpired), e.g. against an
        // older daemon that emits `event: endpoint` slightly before registering the session map.
        let mut last_sse_err: Option<String> = None;
        for attempt in 0..2 {
            match SseDaemonTransport::connect(
                &self.target.base_url,
                &self.target.session_id,
                self.target.auth_token.as_deref(),
                self.connect_timeout,
            )
            .await
            {
                Ok(transport) => match client_config.clone().serve(transport).await {
                    Ok(service) => {
                        let peer = service.peer().clone();
                        *guard = Some(ActiveDaemon {
                            #[cfg(test)]
                            mode: BridgeMode::Sse,
                            service,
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
        eprintln!(
            "[McpHub][client] daemon SSE unavailable ({sse_reason}); falling back to `McpHub stdio`"
        );

        let transport = spawn_stdio_fallback(&self.target.binary_path, &self.target.hub_dir)?;
        let service = client_config
            .serve(transport)
            .await
            .map_err(|err| format!("stdio fallback initialize failed: {err}"))?;
        let peer = service.peer().clone();
        *guard = Some(ActiveDaemon {
            #[cfg(test)]
            mode: BridgeMode::StdioFallback,
            service,
        });
        Ok(peer)
    }
}

/// Spawns `McpHub stdio` as a child process transport (cross-platform: macOS, Linux, Windows).
fn spawn_stdio_fallback(binary_path: &Path, hub_dir: &Path) -> Result<TokioChildProcess, String> {
    let mut command = tokio::process::Command::new(binary_path);
    command.arg("stdio");
    command.env("MCPHUB_HOME", hub_dir);
    TokioChildProcess::new(command).map_err(|err| {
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
