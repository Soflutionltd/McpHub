//! Client MCP "Streamable HTTP" pour les serveurs distants (sans mcp-remote).
//!
//! - POST JSON-RPC, réponse en JSON ou en flux SSE (on lit jusqu'à la réponse attendue) ;
//! - en-têtes `Mcp-Session-Id` (si le serveur en donne un) et `MCP-Protocol-Version` ;
//! - authentification : en-têtes fixes de la config (`headers`, avec ${VAR}) et/ou OAuth
//!   (jeton du Trousseau, rafraîchi tout seul ; sur 401, un rafraîchissement puis une erreur
//!   claire « McpHub oauth login SERVEUR » plutôt qu'un navigateur ouvert sans prévenir).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use tokio::sync::Mutex;

pub struct RemoteClient {
    server: String,
    url: String,
    headers: Vec<(String, String)>,
    oauth: bool,
    http: reqwest::Client,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl RemoteClient {
    pub fn new(server: &str, url: &str, headers: &HashMap<String, String>, oauth: bool) -> Self {
        let mut hs: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        hs.sort();
        Self {
            server: server.to_string(),
            url: url.to_string(),
            headers: hs,
            oauth,
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(15))
                .user_agent(concat!("McpHub/", env!("CARGO_PKG_VERSION")))
                .build()
                .unwrap_or_default(),
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }
    }

    async fn post(&self, body: &Value, token: Option<&str>) -> Result<reqwest::Response, String> {
        let mut req = self
            .http
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {}", t));
        }
        if let Some(s) = self.session.lock().await.clone() {
            req = req.header("Mcp-Session-Id", s);
        }
        if let Some(p) = self.protocol.lock().await.clone() {
            req = req.header("MCP-Protocol-Version", p);
        }
        req.json(body)
            .send()
            .await
            .map_err(|e| format!("Read error: {} injoignable : {}", self.server, e))
    }

    /// Envoie avec authentification ; sur 401, rafraîchit une fois puis abandonne proprement.
    async fn send(&self, body: &Value) -> Result<reqwest::Response, String> {
        let mut token = if self.oauth {
            crate::oauth::access_token(&self.server, &self.url).await?
        } else {
            None
        };
        let mut retried = false;
        loop {
            let resp = self.post(body, token.as_deref()).await?;
            if resp.status().as_u16() == 401 && self.oauth && !retried {
                retried = true;
                if let Ok(Some(t)) =
                    crate::oauth::force_refresh(&self.server, &self.url, token.as_deref()).await
                {
                    token = Some(t);
                    continue;
                }
                return Err(crate::token_watch::auth_failure_message(&self.server, true));
            }
            if resp.status().as_u16() == 401 {
                return Err(crate::token_watch::auth_failure_message(
                    &self.server,
                    self.oauth,
                ));
            }
            if resp.status().as_u16() == 404 && self.session.lock().await.is_some() {
                *self.session.lock().await = None;
                return Err(format!(
                    "Server closed connection: session {} expiree",
                    self.server
                ));
            }
            return Ok(resp);
        }
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = self.send(&body).await?;
        if method == "initialize" {
            if let Some(s) = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
            {
                *self.session.lock().await = Some(s.to_string());
            }
        }
        let status = resp.status();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "MCP error: HTTP {} de {} : {}",
                status,
                self.server,
                crate::redaction::redact_text(&text.chars().take(300).collect::<String>())
            ));
        }
        if resp
            .content_length()
            .is_some_and(|l| l as usize > MAX_SSE_BYTES)
        {
            return Err(format!(
                "Read error: reponse de {} trop volumineuse",
                self.server
            ));
        }
        let message = if ctype.starts_with("text/event-stream") {
            read_sse_response(resp, id, &self.server).await?
        } else {
            resp.json::<Value>()
                .await
                .map_err(|e| format!("Read error: reponse illisible de {} : {}", self.server, e))?
        };
        let message = match message {
            Value::Array(items) => items
                .into_iter()
                .find(|m| m.get("id").and_then(|v| v.as_u64()) == Some(id))
                .ok_or_else(|| {
                    format!(
                        "MCP error: reponse sans l'identifiant attendu de {}",
                        self.server
                    )
                })?,
            m => m,
        };
        if let Some(err) = message.get("error") {
            return Err(format!("MCP error: {}", err));
        }
        let result = message.get("result").cloned().unwrap_or(Value::Null);
        if method == "initialize" {
            if let Some(v) = result.get("protocolVersion").and_then(|v| v.as_str()) {
                *self.protocol.lock().await = Some(v.to_string());
            }
        }
        Ok(result)
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let body = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params});
        let resp = self.send(&body).await?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!(
                "MCP error: notification refusee (HTTP {})",
                resp.status()
            ))
        }
    }

    /// Fin de session côté serveur (DELETE), au mieux.
    pub async fn close(&self) {
        let Some(s) = self.session.lock().await.take() else {
            return;
        };
        let mut req = self.http.delete(&self.url).header("Mcp-Session-Id", s);
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), req.send()).await;
    }
}

/// Taille maximale d'une réponse (flux SSE) : 64 Mo.
const MAX_SSE_BYTES: usize = 64 * 1024 * 1024;

/// Lit un flux SSE jusqu'au message JSON-RPC portant l'identifiant attendu.
/// Vrai si ce message est la réponse à notre requête `id`. Une requête que le serveur nous adresse
/// peut porter le même identifiant : elle n'a ni `result` ni `error`.
fn is_reply_to(message: &Value, id: u64) -> bool {
    message.get("id").and_then(|x| x.as_u64()) == Some(id)
        && (message.get("result").is_some() || message.get("error").is_some())
}

async fn read_sse_response(
    mut resp: reqwest::Response,
    id: u64,
    server: &str,
) -> Result<Value, String> {
    // Octets bruts : un caractère UTF-8 peut être coupé entre deux morceaux réseau, on ne
    // décode donc que des lignes complètes.
    let mut buf: Vec<u8> = Vec::new();
    let mut data = String::new();
    loop {
        let chunk = resp
            .chunk()
            .await
            .map_err(|e| format!("Read error: flux SSE : {}", e))?;
        let Some(chunk) = chunk else {
            // Dernier événement sans ligne vide finale.
            let tail = String::from_utf8_lossy(&buf).to_string();
            for line in tail.lines() {
                if let Some(d) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(d.strip_prefix(' ').unwrap_or(d));
                }
            }
            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                if v.get("id").is_none() && v["method"] == "notifications/tools/list_changed" {
                    crate::child::notify_tools_changed(server, true);
                }
                if is_reply_to(&v, id) {
                    return Ok(v);
                }
            }
            return Err("Server closed connection: flux SSE termine sans reponse".into());
        };
        buf.extend_from_slice(&chunk);
        if buf.len() + data.len() > MAX_SSE_BYTES {
            return Err("Read error: reponse SSE trop volumineuse".into());
        }
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw[..raw.len() - 1])
                .trim_end_matches('\r')
                .to_string();
            if line.is_empty() {
                if !data.is_empty() {
                    if let Ok(v) = serde_json::from_str::<Value>(&data) {
                        if v.get("id").is_none()
                            && v["method"] == "notifications/tools/list_changed"
                        {
                            crate::child::notify_tools_changed(server, true);
                        }
                        if is_reply_to(&v, id) {
                            return Ok(v);
                        }
                    }
                    data.clear();
                }
                continue;
            }
            if let Some(d) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(d.strip_prefix(' ').unwrap_or(d));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Faux serveur distant qui répond en flux : deux `notifications/progress`, espacées, puis la
    /// réponse. Renvoie son adresse.
    async fn streaming_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf: Vec<u8> = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap();
                if buf.len() >= end + 4 + length {
                    break buf[end + 4..end + 4 + length].to_vec();
                }
            };
            let request: Value = serde_json::from_slice(&body).unwrap();
            let token = request["params"]["_meta"]["progressToken"].clone();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for step in 1..=2 {
                let progress = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": { "progressToken": token, "progress": step, "message": "en cours" }
                });
                stream
                    .write_all(format!("event: message\ndata: {}\n\n", progress).as_bytes())
                    .await
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            let reply = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": { "content": [{ "type": "text", "text": format!("jeton {}", token) }] }
            });
            stream
                .write_all(format!("event: message\ndata: {}\n\n", reply).as_bytes())
                .await
                .unwrap();
        });
        url
    }

    /// Faux serveur qui envoie `events` tel quel en flux, puis ferme la connexion.
    async fn raw_stream_server(events: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf: Vec<u8> = Vec::new();
            while !buf.windows(2).any(|w| w == b"{}") {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(events.as_bytes()).await.unwrap();
        });
        url
    }

    #[tokio::test]
    async fn une_requete_du_serveur_en_fin_de_flux_n_est_pas_la_reponse() {
        // Le flux se ferme sur une requête du serveur qui porte notre identifiant (1), sans ligne
        // vide finale : ce n'est pas une réponse.
        let url = raw_stream_server(
            ": keepalive\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
        )
        .await;
        let client = RemoteClient::new("flux", &url, &HashMap::new(), false);
        let error = client
            .request("tools/call", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(error.contains("flux SSE termine sans reponse"), "{}", error);
    }

    #[tokio::test]
    async fn une_reponse_en_fin_de_flux_sans_ligne_vide_est_rendue() {
        let url = raw_stream_server(
            ": keepalive\n\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
        )
        .await;
        let client = RemoteClient::new("flux", &url, &HashMap::new(), false);
        let result = client
            .request("tools/call", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(result["ok"], true);
    }

    #[tokio::test]
    async fn une_reponse_en_flux_avec_progression_rend_le_resultat() {
        let url = streaming_server().await;
        let client = RemoteClient::new("flux", &url, &HashMap::new(), false);
        let began = std::time::Instant::now();
        let result = client
            .request(
                "tools/call",
                serde_json::json!({
                    "name": "long",
                    "arguments": {},
                    "_meta": { "progressToken": 7 }
                }),
            )
            .await
            .unwrap();
        // Les messages d'avancement sont écartés : seul le résultat revient, après eux.
        assert_eq!(result["content"][0]["text"], "jeton 7");
        assert!(
            began.elapsed() >= std::time::Duration::from_millis(300),
            "{:?}",
            began.elapsed()
        );
    }
}
