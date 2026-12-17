/// SSE transport for MCP protocol.
/// Allows clients (Cursor, Claude Desktop) to connect via HTTP instead of stdio.
/// Sessions are managed via channels for zero-copy message passing.
///
/// Safety:
/// - TCP keepalive enabled to detect half-open connections
/// - Session reaper cleans stale sessions every 60s
/// - Write + flush errors both trigger session teardown
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};

use crate::protocol::JsonRpcRequest;
use crate::proxy::ProxyServer;

/// A single SSE client session.
struct SseSession {
    bindings: Arc<crate::budget::Bindings>,
    tx: mpsc::Sender<Vec<u8>>,
    last_activity: Instant,
    /// Profil client choisi à la connexion (GET /sse?profile=...).
    profile: Option<String>,
    /// Conversations vues sur cette connexion (une par client McpHub, en pratique).
    conversations: Conversations,
}

/// Conversations d'une connexion, par identifiant. Gardées hors de la session : la connexion les
/// lit encore après que la session a été retirée (fermée, expirée).
type Conversations = Arc<std::sync::Mutex<HashMap<String, crate::child::CallSession>>>;

/// Native clients opt in to empty acknowledgements on a reusable POST socket.
/// JSON-RPC results still travel exclusively on the session's event stream.
pub const REUSE_HEADER: &str = "x-mcphub-reuse";

#[derive(Debug)]
pub enum MessageAck {
    Request,
    Notification,
}

impl MessageAck {
    pub fn response(self, reuse: bool) -> Vec<u8> {
        match (self, reuse) {
            (Self::Request, true) => {
                b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n"
                    .to_vec()
            }
            (Self::Notification, true) => {
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n".to_vec()
            }
            (Self::Request, false) => http_response(202, "Accepted", "{\"ok\":true}"),
            (Self::Notification, false) => http_response(200, "OK", "{\"ok\":true}"),
        }
    }
}

/// Manages all active SSE sessions.
pub struct SseManager {
    sessions: Arc<Mutex<HashMap<String, SseSession>>>,
}

/// Max time a session can be idle before reaper kills it (5 minutes).
const SESSION_TIMEOUT_SECS: u64 = 300;
/// Reaper interval.
const REAPER_INTERVAL_SECS: u64 = 60;
/// SSE keepalive interval.
const KEEPALIVE_INTERVAL_SECS: u64 = 15;
/// Délai entre la déconnexion d'un client et l'annonce de la fin de sa conversation aux serveurs :
/// un client qui se reconnecte (coupure, redémarrage du démon) reprend la même conversation.
const CONVERSATION_GRACE_SECS: u64 = 30;
/// Attente maximale d'une place dans le canal d'une session avant de la fermer.
const SEND_TIMEOUT_SECS: u64 = 30;

impl SseManager {
    pub fn new() -> Self {
        let manager = Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
        };
        // Start session reaper
        let sessions_ref = manager.sessions.clone();
        tokio::spawn(async move {
            session_reaper(sessions_ref).await;
        });
        manager
    }

    /// Handle GET /sse — establish long-lived SSE connection.
    /// Sends endpoint event, then streams responses until client disconnects.
    pub async fn handle_connect(
        &self,
        mut stream: TcpStream,
        bindings: crate::budget::Bindings,
        profile: Option<String>,
        conversation: Option<crate::child::CallSession>,
        proxy: Option<Arc<ProxyServer>>,
    ) {
        let session_id = generate_session_id();

        // Enable TCP keepalive to detect half-open connections.
        // OS will send probes after idle; dead peers detected in ~30-75s.
        configure_tcp_keepalive(&stream);

        // SSE response headers
        let headers = "HTTP/1.1 200 OK\r\n\
             Content-Type: text/event-stream\r\n\
             Cache-Control: no-cache\r\n\
             Connection: keep-alive\r\n\
             \r\n";

        if stream.write_all(headers.as_bytes()).await.is_err() {
            return;
        }

        // Register the session BEFORE emitting `event: endpoint`: a fast client (such as the
        // native Rust client) can POST `/message?sessionId=...` within sub-millisecond latency
        // after reading the endpoint event, which would otherwise race with the map insert and
        // receive a spurious 404.
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
        // La conversation déclarée à la connexion : un client reconnecté la porte tout de suite,
        // sans attendre son prochain appel d'outil.
        let conversations = Conversations::default();
        if let Some(conversation) = conversation {
            conversations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(conversation.id.clone(), conversation);
        }

        {
            let mut sessions = self.sessions.lock().await;
            sessions.insert(
                session_id.clone(),
                SseSession {
                    bindings: Arc::new(bindings),
                    tx,
                    last_activity: Instant::now(),
                    profile,
                    conversations: conversations.clone(),
                },
            );
        }

        // Send endpoint event — tells client where to POST messages
        let endpoint_event = format!(
            "event: endpoint\ndata: /message?sessionId={}\n\n",
            session_id
        );
        if write_and_flush(&mut stream, endpoint_event.as_bytes())
            .await
            .is_err()
        {
            self.sessions.lock().await.remove(&session_id);
            return;
        }

        eprintln!("[McpHub][SSE] Client connected: {}", session_id);

        // Stream events until disconnect.
        // Keepalive every 15s to detect dead connections faster than TCP keepalive alone.
        loop {
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Some(event) => {
                            if write_and_flush(&mut stream, &event).await.is_err() {
                                break;
                            }
                            touch_session(&self.sessions, &session_id).await;
                        }
                        None => break, // Channel dropped (session reaped or server shutdown)
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(KEEPALIVE_INTERVAL_SECS)) => {
                    if write_and_flush(&mut stream, b": keepalive\n\n").await.is_err() {
                        break;
                    }
                    touch_session(&self.sessions, &session_id).await;
                }
            }
        }

        // Cleanup: remove session from map
        {
            let mut sessions = self.sessions.lock().await;
            sessions.remove(&session_id);
        }
        // Explicitly shutdown the socket
        let _ = stream.shutdown().await;
        eprintln!("[McpHub][SSE] Client disconnected: {}", session_id);

        // Les conversations de cette connexion sont terminées, sauf si leur client revient.
        let ended: Vec<crate::child::CallSession> = conversations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        if let (Some(proxy), false) = (proxy, ended.is_empty()) {
            let sessions = self.sessions.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(CONVERSATION_GRACE_SECS)).await;
                for conversation in gone(&sessions, ended).await {
                    proxy.conversation_closed(&conversation).await;
                }
            });
        }
    }

    /// Handle POST /message?sessionId=xxx — process JSON-RPC and send response via SSE.
    /// HTTP errors always close the connection.
    pub async fn handle_message(
        &self,
        session_id: &str,
        body: &str,
        proxy: &Arc<ProxyServer>,
    ) -> Result<MessageAck, Vec<u8>> {
        // Parse JSON-RPC request
        let request: JsonRpcRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => {
                return Err(http_response(
                    400,
                    "Bad Request",
                    &format!("{{\"error\":\"Invalid JSON-RPC: {}\"}}", e),
                ));
            }
        };

        let has_id = request.id.is_some();

        // Session vérifiée AVANT d'exécuter : un 404 garantit au client que rien n'a tourné
        // (il peut alors renvoyer la requête sans risque de double exécution).
        let (profile, tx, bindings) = {
            let mut sessions = self.sessions.lock().await;
            match sessions.get_mut(session_id) {
                Some(s) => {
                    s.last_activity = Instant::now();
                    if let Some(conversation) = conversation_of(&request) {
                        s.conversations
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(conversation.id.clone(), conversation);
                    }
                    (s.profile.clone(), s.tx.clone(), s.bindings.clone())
                }
                None => {
                    return Err(http_response(
                        404,
                        "Not Found",
                        "{\"error\":\"Session not found\"}",
                    ))
                }
            }
        };
        let response = crate::budget::CONNECTED
            .scope(bindings, proxy.handle_request_in_profile(request, profile))
            .await;

        // Send response through SSE stream
        if let Some(resp) = response {
            let mut event = Vec::with_capacity(512);
            event.extend_from_slice(b"event: message\ndata: ");
            if let Err(e) = serde_json::to_writer(&mut event, &resp) {
                eprintln!("[McpHub][SSE] Serialize error: {}", e);
                return Err(http_response(
                    500,
                    "Internal Server Error",
                    "{\"error\":\"Serialize failed\"}",
                ));
            }
            event.extend_from_slice(b"\n\n");

            // Une réponse jetée laisserait le client attendre jusqu'à son délai. Canal plein trop
            // longtemps = client bloqué : la session est fermée, le client voit la coupure.
            match tokio::time::timeout(
                std::time::Duration::from_secs(SEND_TIMEOUT_SECS),
                tx.send(event),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    self.sessions.lock().await.remove(session_id);
                    return Err(http_response(410, "Gone", "{\"error\":\"Session closed\"}"));
                }
                Err(_) => {
                    eprintln!(
                        "[McpHub][SSE] Session {} : client trop lent ({} s), session fermee",
                        session_id, SEND_TIMEOUT_SECS
                    );
                    self.sessions.lock().await.remove(session_id);
                    return Err(http_response(
                        503,
                        "Service Unavailable",
                        "{\"error\":\"Client too slow, session closed\"}",
                    ));
                }
            }
        }

        Ok(if has_id {
            MessageAck::Request
        } else {
            MessageAck::Notification
        })
    }

    /// Get active session count.
    #[allow(dead_code)]
    pub async fn session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }
}

/// Extract sessionId from query string: /message?sessionId=xxx
pub fn extract_session_id(path: &str) -> Option<String> {
    let query = path.split('?').nth(1)?;
    for param in query.split('&') {
        if let Some(val) = param.strip_prefix("sessionId=") {
            return Some(val.to_string());
        }
    }
    None
}

/// Write bytes + flush. Returns Err if either fails.
async fn write_and_flush(stream: &mut TcpStream, data: &[u8]) -> Result<(), ()> {
    if stream.write_all(data).await.is_err() {
        return Err(());
    }
    if stream.flush().await.is_err() {
        return Err(());
    }
    Ok(())
}

/// Configure TCP keepalive on the socket to detect dead peers.
fn configure_tcp_keepalive(stream: &TcpStream) {
    use std::time::Duration;
    let sock_ref = socket2::SockRef::from(stream);
    let mut ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        ka = ka.with_retries(3);
    }
    let _ = sock_ref.set_tcp_keepalive(&ka);
    let _ = sock_ref.set_nodelay(true);
}

/// La conversation qu'un appel d'outil déclare (`_mcphub_context` posé par le client McpHub).
fn conversation_of(request: &JsonRpcRequest) -> Option<crate::child::CallSession> {
    if request.method != "tools/call" {
        return None;
    }
    crate::tenant::CallOrigin::from_args(request.params.get("arguments")?).session
}

/// Parmi des conversations dont la connexion s'est fermée, celles qu'aucune connexion ouverte ne
/// porte : les autres ont été reprises par leur client, reconnecté entre-temps.
async fn gone(
    sessions: &Arc<Mutex<HashMap<String, SseSession>>>,
    ended: Vec<crate::child::CallSession>,
) -> Vec<crate::child::CallSession> {
    let sessions = sessions.lock().await;
    ended
        .into_iter()
        .filter(|conversation| {
            !sessions.values().any(|session| {
                session
                    .conversations
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(&conversation.id)
            })
        })
        .collect()
}

/// Periodically reap stale sessions (no successful reads/writes for SESSION_TIMEOUT_SECS).
/// Dropping the sender half of the channel causes the SSE loop to break.
async fn session_reaper(sessions: Arc<Mutex<HashMap<String, SseSession>>>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(REAPER_INTERVAL_SECS)).await;
        let mut map = sessions.lock().await;
        let stale: Vec<String> = map
            .iter()
            .filter(|(_, s)| s.last_activity.elapsed().as_secs() > SESSION_TIMEOUT_SECS)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &stale {
            map.remove(id);
            eprintln!("[McpHub][SSE] Reaped stale session: {}", id);
        }
    }
}

async fn touch_session(sessions: &Arc<Mutex<HashMap<String, SseSession>>>, session_id: &str) {
    let mut sessions = sessions.lock().await;
    if let Some(session) = sessions.get_mut(session_id) {
        session.last_activity = Instant::now();
    }
}

/// Generate a random session ID (no uuid crate needed).
fn generate_session_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{:x}-{:x}-{:x}", nanos, pid, count)
}

fn http_response(status: u16, status_text: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        status,
        status_text,
        body.len(),
        body
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_inconnue_refusee_avant_execution() {
        let proxy = Arc::new(ProxyServer::new(crate::config::ProxyConfig {
            audit: crate::audit::AuditConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        }));
        let manager = SseManager::new();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mcphub_status","arguments":{}}}"#;
        let response = manager
            .handle_message("absente", body, &proxy)
            .await
            .unwrap_err();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 404"));
    }

    #[tokio::test]
    async fn conversation_notee_puis_terminee_sauf_si_son_client_revient() {
        let proxy = Arc::new(ProxyServer::new(crate::config::ProxyConfig {
            audit: crate::audit::AuditConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        }));
        let manager = SseManager::new();
        let open = |id: &str| {
            let (tx, rx) = mpsc::channel::<Vec<u8>>(8);
            let conversations = Conversations::default();
            let session = SseSession {
                bindings: Default::default(),
                tx,
                last_activity: Instant::now(),
                profile: None,
                conversations: conversations.clone(),
            };
            (id.to_string(), session, conversations, rx)
        };
        let (first_id, first, first_seen, _first_rx) = open("connexion-1");
        manager.sessions.lock().await.insert(first_id, first);
        let call = |conversation: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"mcphub_status","arguments":{{"_mcphub_context":{{"session":"{}","client":"cursor"}}}}}}}}"#,
                conversation
            )
        };
        manager
            .handle_message("connexion-1", &call("conv-a"), &proxy)
            .await
            .unwrap();
        // Un appel sans conversation déclarée (agent branché sans le client) ne note rien.
        let bare = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"mcphub_status","arguments":{}}}"#;
        manager
            .handle_message("connexion-1", bare, &proxy)
            .await
            .unwrap();
        let ended: Vec<_> = first_seen.lock().unwrap().values().cloned().collect();
        assert_eq!(
            ended,
            vec![crate::child::CallSession {
                id: "conv-a".into(),
                client: Some("cursor".into()),
            }]
        );

        // Connexion fermée, client reconnecté sur une autre : la conversation continue.
        manager.sessions.lock().await.remove("connexion-1");
        let (second_id, second, _second_seen, _second_rx) = open("connexion-2");
        manager.sessions.lock().await.insert(second_id, second);
        manager
            .handle_message("connexion-2", &call("conv-a"), &proxy)
            .await
            .unwrap();
        assert!(gone(&manager.sessions, ended.clone()).await.is_empty());

        // Plus aucune connexion ne la porte : elle est terminée.
        manager.sessions.lock().await.remove("connexion-2");
        assert_eq!(gone(&manager.sessions, ended.clone()).await, ended);
    }

    #[tokio::test]
    async fn touch_session_refreshes_activity_for_keepalive() {
        let (tx, _rx) = mpsc::channel::<Vec<u8>>(1);
        let sessions = Arc::new(Mutex::new(HashMap::from([(
            "session-1".to_string(),
            SseSession {
                bindings: Default::default(),
                tx,
                last_activity: Instant::now()
                    - std::time::Duration::from_secs(SESSION_TIMEOUT_SECS + 10),
                profile: None,
                conversations: Conversations::default(),
            },
        )])));

        touch_session(&sessions, "session-1").await;

        let sessions = sessions.lock().await;
        let elapsed = sessions
            .get("session-1")
            .expect("session should still exist")
            .last_activity
            .elapsed();

        assert!(elapsed.as_secs() < SESSION_TIMEOUT_SECS);
    }
}
