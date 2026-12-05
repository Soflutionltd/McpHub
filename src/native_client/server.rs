//! Native MCP stdio server for `McpHub client` (prototype).
//!
//! Exposes a standard MCP server over stdio backed by `DaemonBridge` (SSE + stdio fallback),
//! and enforces the protocol gate for `server/discover` when `serve_skills` is disabled so that
//! `server/discover` returns JSON-RPC `-32601` (Method not found) instead of `rmcp`'s default
//! `UNSUPPORTED_PROTOCOL_VERSION` / missing-metadata error.

use std::borrow::Cow;
use std::future::Future;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientJsonRpcMessage, ClientRequest,
    DiscoverRequestMethod, ErrorData, Implementation, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ServerCapabilities, ServerConfig, ServerJsonRpcMessage,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::Transport;
use rmcp::{ErrorData as McpError, ServerHandler};

use super::transport::SharedBridge;

/// Wraps a server transport to reject `server/discover` with JSON-RPC `-32601` when `serve_skills`
/// is disabled.
///
/// Why this wrapper is needed: in `rmcp 3.12.1`, incoming `server/discover` requests pass through
/// `validate_request_meta` before reaching `ServerHandler::discover`. When `2026-07-28` is omitted
/// from `supported_protocol_versions()`, `rmcp` responds with `UNSUPPORTED_PROTOCOL_VERSION` (or
/// `-32602` if `_meta` is omitted) instead of `-32601` (Method not found), which breaks older
/// client compatibility verified by `client/test-skills.js`.
pub struct ProtocolGateTransport<T> {
    inner: T,
    allow_discover: bool,
}

impl<T> ProtocolGateTransport<T> {
    pub fn new(inner: T, allow_discover: bool) -> Self {
        Self {
            inner,
            allow_discover,
        }
    }
}

impl<T> Transport<RoleServer> for ProtocolGateTransport<T>
where
    T: Transport<RoleServer>,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        loop {
            let message = self.inner.receive().await?;
            if !self.allow_discover {
                if let ClientJsonRpcMessage::Request(ref req) = message {
                    if matches!(req.request, ClientRequest::DiscoverRequest(_)) {
                        let error = ServerJsonRpcMessage::error(
                            ErrorData::method_not_found::<DiscoverRequestMethod>(),
                            Some(req.id.clone()),
                        );
                        if self.inner.send(error).await.is_err() {
                            return None;
                        }
                        continue;
                    }
                }
            }
            return Some(message);
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// Prototype MCP server handler for `McpHub client`.
#[derive(Clone)]
pub struct NativeClientServer {
    bridge: SharedBridge,
    serve_skills: bool,
}

impl NativeClientServer {
    pub fn new(bridge: SharedBridge, serve_skills: bool) -> Self {
        Self {
            bridge,
            serve_skills,
        }
    }
}

impl ServerHandler for NativeClientServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .build();
        let version = if self.serve_skills {
            ProtocolVersion::V_2026_07_28
        } else {
            ProtocolVersion::V_2025_11_25
        };
        ServerConfig::new(capabilities)
            .with_protocol_version(version)
            .with_server_info(Implementation::new("McpHub", env!("CARGO_PKG_VERSION")))
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        if self.serve_skills {
            Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
        } else {
            Cow::Borrowed(ProtocolVersion::known_up_to(&ProtocolVersion::V_2025_11_25))
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.bridge
            .list_tools(request)
            .await
            .map_err(|msg| McpError::internal_error(msg, None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let result = self
            .bridge
            .call_tool(request)
            .await
            .map_err(|msg| McpError::internal_error(msg, None))?;
        Ok(CallToolResponse::Complete(result))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::ServiceExt;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;
    use crate::native_client::transport::{BridgeMode, DaemonBridge, DaemonTarget};

    /// Spins up a minimal local HTTP SSE mock daemon speaking the exact `src/sse.rs` wire format.
    async fn spawn_mock_sse_daemon() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        let (sse_tx, sse_rx) = mpsc::channel::<String>(32);
        let sse_tx_shared = Arc::new(sse_tx);
        let sse_rx_slot = Arc::new(tokio::sync::Mutex::new(Some(sse_rx)));

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = sse_tx_shared.clone();
                let rx_slot = sse_rx_slot.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("GET /sse") {
                        let headers = "HTTP/1.1 200 OK\r\n\
                             Content-Type: text/event-stream\r\n\
                             Cache-Control: no-cache\r\n\
                             Connection: keep-alive\r\n\r\n\
                             event: endpoint\ndata: /message?sessionId=mock-1\n\n";
                        if stream.write_all(headers.as_bytes()).await.is_err() {
                            return;
                        }
                        let _ = stream.flush().await;
                        let Some(mut rx) = rx_slot.lock().await.take() else {
                            return;
                        };
                        while let Some(msg) = rx.recv().await {
                            let frame = format!("event: message\ndata: {msg}\n\n");
                            if stream.write_all(frame.as_bytes()).await.is_err() {
                                break;
                            }
                            let _ = stream.flush().await;
                        }
                    } else if first_line.starts_with("POST /message?sessionId=mock-1") {
                        let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                        let resp_http =
                            "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp_http.as_bytes()).await;
                        let _ = stream.flush().await;

                        let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
                        let id = parsed.get("id").cloned();
                        let reply = match method {
                            "initialize" => Some(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2025-11-25",
                                    "capabilities": { "tools": { "listChanged": true } },
                                    "serverInfo": { "name": "McpHub", "version": "5.21.2" }
                                }
                            })),
                            "tools/list" => Some(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [
                                        {
                                            "name": "mcphub_status",
                                            "description": "Daemon status",
                                            "inputSchema": { "type": "object", "properties": {} }
                                        },
                                        {
                                            "name": "mcphub_call",
                                            "description": "Call any server tool",
                                            "inputSchema": { "type": "object", "properties": {} }
                                        }
                                    ]
                                }
                            })),
                            "tools/call" => Some(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{ "type": "text", "text": "mock-ok" }]
                                }
                            })),
                            _ => None,
                        };
                        if let Some(reply) = reply {
                            let _ = tx.send(reply.to_string()).await;
                        }
                    }
                });
            }
        });

        // Give the accept loop a tick.
        tokio::task::yield_now().await;
        (base_url, handle)
    }

    async fn send_json_line(
        writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
        value: &Value,
    ) {
        let mut line = value.to_string();
        line.push('\n');
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn read_json_line(
        reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    ) -> Value {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(line.trim()).expect("valid JSON-RPC line")
    }

    #[tokio::test]
    async fn server_discover_returns_minus_32601_when_skills_disabled() {
        let bridge = Arc::new(
            DaemonBridge::new(DaemonTarget {
                base_url: "http://127.0.0.1:1".to_string(),
                auth_token: None,
                session_id: "test-session".to_string(),
                binary_path: PathBuf::from("/nonexistent"),
                hub_dir: PathBuf::from("/tmp"),
            })
            .with_stdio_fallback(false),
        );

        let (client_io, server_io) = tokio::io::duplex(8192);
        let (server_read, server_write) = tokio::io::split(server_io);
        let raw_transport = AsyncRwTransport::new_server(server_read, server_write);
        let gated = ProtocolGateTransport::new(raw_transport, false);
        let server = NativeClientServer::new(bridge, false);

        let server_task = tokio::spawn(async move {
            let _ = server.serve(gated).await;
        });

        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_read);

        // 1. Modern 2026-07-28 client sends server/discover before initialize -> must get -32601.
        send_json_line(
            &mut client_write,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "server/discover",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientInfo": { "name": "modern-client", "version": "1.0.0" },
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            }),
        )
        .await;
        let discover_reply = read_json_line(&mut reader).await;
        assert_eq!(
            discover_reply["error"]["code"],
            json!(-32601),
            "expected -32601 on server/discover when skills disabled, got: {discover_reply}"
        );

        // 2. Older client can still initialize cleanly on 2025-11-25 afterwards.
        send_json_line(
            &mut client_write,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "older-client", "version": "1.0.0" }
                }
            }),
        )
        .await;
        let init_reply = read_json_line(&mut reader).await;
        assert_eq!(init_reply["result"]["protocolVersion"], json!("2025-11-25"));
        assert_eq!(
            init_reply["result"]["capabilities"],
            json!({ "tools": { "listChanged": true } })
        );

        drop(client_write);
        drop(reader);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn sse_relay_forwards_tools_list_and_tools_call() {
        let (base_url, mock_task) = spawn_mock_sse_daemon().await;
        let bridge = Arc::new(
            DaemonBridge::new(DaemonTarget {
                base_url,
                auth_token: None,
                session_id: "sess-1".to_string(),
                binary_path: PathBuf::from("/nonexistent"),
                hub_dir: PathBuf::from("/tmp"),
            })
            .with_stdio_fallback(false),
        );

        let (client_io, server_io) = tokio::io::duplex(16384);
        let (server_read, server_write) = tokio::io::split(server_io);
        let gated = ProtocolGateTransport::new(
            AsyncRwTransport::new_server(server_read, server_write),
            false,
        );
        let server = NativeClientServer::new(bridge.clone(), false);

        let server_task = tokio::spawn(async move {
            if let Ok(running) = server.serve(gated).await {
                let _ = running.waiting().await;
            }
        });

        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_read);

        send_json_line(
            &mut client_write,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "test-client", "version": "1.0.0" }
                }
            }),
        )
        .await;
        let init_reply = read_json_line(&mut reader).await;
        assert_eq!(init_reply["result"]["serverInfo"]["name"], json!("McpHub"));

        send_json_line(
            &mut client_write,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;

        send_json_line(
            &mut client_write,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        )
        .await;
        let tools_reply = read_json_line(&mut reader).await;
        let names: Vec<&str> = tools_reply["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(names, vec!["mcphub_status", "mcphub_call"]);
        assert_eq!(bridge.mode().await, Some(BridgeMode::Sse));

        send_json_line(
            &mut client_write,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "mcphub_status", "arguments": {} }
            }),
        )
        .await;
        let call_reply = read_json_line(&mut reader).await;
        assert_eq!(call_reply["result"]["content"][0]["text"], json!("mock-ok"));

        drop(client_write);
        drop(reader);
        bridge.shutdown().await;
        mock_task.abort();
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn server_discover_succeeds_when_skills_enabled() {
        let bridge = Arc::new(
            DaemonBridge::new(DaemonTarget {
                base_url: "http://127.0.0.1:1".to_string(),
                auth_token: None,
                session_id: "test-session".to_string(),
                binary_path: PathBuf::from("/nonexistent"),
                hub_dir: PathBuf::from("/tmp"),
            })
            .with_stdio_fallback(false),
        );

        let (client_io, server_io) = tokio::io::duplex(8192);
        let (server_read, server_write) = tokio::io::split(server_io);
        let gated = ProtocolGateTransport::new(
            AsyncRwTransport::new_server(server_read, server_write),
            true,
        );
        let server = NativeClientServer::new(bridge, true);

        let server_task = tokio::spawn(async move {
            let _ = server.serve(gated).await;
        });

        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_read);

        send_json_line(
            &mut client_write,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "server/discover",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientInfo": { "name": "modern-client", "version": "1.0.0" },
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            }),
        )
        .await;
        let discover_reply = read_json_line(&mut reader).await;
        let versions = discover_reply["result"]["supportedVersions"]
            .as_array()
            .expect("supportedVersions array");
        assert!(
            versions.iter().any(|v| v == "2026-07-28"),
            "expected 2026-07-28 in discover result: {discover_reply}"
        );

        drop(client_write);
        drop(reader);
        let _ = server_task.await;
    }
}
