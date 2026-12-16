//! OAuth 2.1 partagé pour les serveurs MCP distants (spec MCP 2025-06-18 / 2026-07-28).
//!
//! Remplace `mcp-remote` (un processus Node par serveur, jetons en clair dans ~/.mcp-auth) :
//! - découverte : métadonnées de ressource protégée (RFC 9728) puis du serveur d'autorisation
//!   (RFC 8414 / OpenID), avec repli sur les anciens chemins par défaut ;
//! - enregistrement dynamique du client (RFC 7591), PKCE S256, indicateur de ressource (RFC 8707) ;
//! - retour du navigateur sur le démon lui-même (http://localhost:24680/oauth/callback) ;
//! - jetons et client dans le Trousseau macOS, rafraîchis automatiquement ;
//! - import des connexions existantes de mcp-remote (aucune reconnexion à refaire).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CALLBACK_PATH: &str = "/oauth/callback";

pub fn redirect_uri() -> String {
    format!(
        "http://localhost:{}{}",
        crate::instance::port(),
        CALLBACK_PATH
    )
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AuthServerMeta {
    #[serde(default)]
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_endpoint: Option<String>,
    /// Méthodes d'authentification du client acceptées par le serveur de jetons (vide = non
    /// annoncé). Supabase refuse un client public (`none`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub token_endpoint_auth_methods_supported: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ClientInfo {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Tokens {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Expiration en millisecondes depuis l'époque Unix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Refus définitif du jeton de rafraîchissement par le serveur d'autorisation (motif, sans
    /// secret) : il n'est plus présenté, la connexion est à refaire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_refused: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Stored {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<AuthServerMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
}

pub const VAULT_PREFIX: &str = "MCPHUB_OAUTH_";

pub fn vault_name(server: &str) -> String {
    let norm: String = server
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{}{}", VAULT_PREFIX, norm)
}

/// Coffre et nom d'élément des jetons d'un serveur : `serveur@tenant` vit dans le coffre du
/// tenant, jamais dans celui de McpHub.
fn storage(server: &str) -> (crate::vault::Scope, String) {
    match crate::tenant::split_instance(server) {
        Some((base, tenant)) => (
            crate::vault::Scope::Tenant(tenant.to_string()),
            vault_name(base),
        ),
        None => (crate::vault::Scope::Hub, vault_name(server)),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ─── Stockage (Trousseau, avec cache mémoire) ───────────────

fn cache() -> std::sync::MutexGuard<'static, HashMap<String, Stored>> {
    static C: OnceLock<Mutex<HashMap<String, Stored>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn load(server: &str) -> Option<Stored> {
    if let Some(s) = cache().get(server) {
        return Some(s.clone());
    }
    let (scope, name) = storage(server);
    let raw = crate::vault::get_in(&scope, &name).ok().flatten()?;
    let s: Stored = serde_json::from_str(&raw).ok()?;
    cache().insert(server.to_string(), s.clone());
    Some(s)
}

/// Relit le Trousseau en ignorant le cache : un autre processus McpHub (démon, stdio,
/// extension Claude) a peut-être renouvelé le jeton entre-temps.
fn load_shared(server: &str) -> Option<Stored> {
    let (scope, name) = storage(server);
    let raw = crate::vault::get_in(&scope, &name).ok().flatten()?;
    let s: Stored = serde_json::from_str(&raw).ok()?;
    cache().insert(server.to_string(), s.clone());
    Some(s)
}

/// Verrou exclusif partagé entre tous les processus McpHub de l'instance. Un jeton de
/// renouvellement ne sert qu'une fois : sans ce verrou, deux processus le présentent
/// chacun de leur côté, et le serveur d'autorisation révoque toute la session.
/// Libéré à la fermeture du fichier, y compris si le processus meurt.
struct CrossProcessLock(std::fs::File);

impl Drop for CrossProcessLock {
    fn drop(&mut self) {
        // Verrou de fichier de la bibliothèque standard : flock sous Unix, LockFileEx sous Windows.
        let _ = self.0.unlock();
    }
}

fn lock_path(server: &str) -> std::path::PathBuf {
    let (scope, name) = storage(server);
    let file = match scope {
        crate::vault::Scope::Hub => format!("{}.lock", name),
        crate::vault::Scope::Tenant(tenant) => format!("{}@{}.lock", name, tenant),
    };
    crate::instance::hub_dir().join("oauth-locks").join(file)
}

fn lock_file(path: &std::path::Path) -> Result<CrossProcessLock, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("verrou OAuth : {}", e))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("verrou OAuth : {}", e))?;
    file.lock().map_err(|e| format!("verrou OAuth : {}", e))?;
    Ok(CrossProcessLock(file))
}

async fn cross_process_lock(server: &str) -> Result<CrossProcessLock, String> {
    let path = lock_path(server);
    tokio::task::spawn_blocking(move || lock_file(&path))
        .await
        .map_err(|e| format!("verrou OAuth : {}", e))?
}

fn is_fresh(tokens: &Tokens) -> bool {
    tokens.expires_at.is_none_or(|e| e > now_ms() + 60_000)
}

/// Après un 401 : le jeton enregistré n'est plus celui qui a été refusé et reste valable.
fn replaced_since(rejected: Option<&str>, stored: &Tokens) -> bool {
    rejected.is_some_and(|r| r != stored.access_token) && is_fresh(stored)
}

#[derive(Debug, PartialEq)]
enum Recovery {
    UseStored(String),
    RetryWith(String),
    GiveUp,
}

/// Après un refus du serveur de jetons : un autre processus a-t-il enregistré un jeton
/// plus récent que celui qui vient d'être présenté ?
fn recovery_after_refusal(used_refresh: &str, latest: Option<&Tokens>) -> Recovery {
    match latest {
        Some(t) if t.refresh_token.as_deref() != Some(used_refresh) => {
            if is_fresh(t) {
                Recovery::UseStored(t.access_token.clone())
            } else if let Some(next) = &t.refresh_token {
                Recovery::RetryWith(next.clone())
            } else {
                Recovery::GiveUp
            }
        }
        _ => Recovery::GiveUp,
    }
}

pub fn save(server: &str, s: &Stored) -> Result<(), String> {
    let raw = serde_json::to_string(s).map_err(|e| e.to_string())?;
    let (scope, name) = storage(server);
    crate::vault::set_in(&scope, &name, &raw)?;
    cache().insert(server.to_string(), s.clone());
    Ok(())
}

pub fn forget(server: &str) -> Result<bool, String> {
    cache().remove(server);
    let (scope, name) = storage(server);
    crate::vault::delete_in(&scope, &name)
}

// ─── Outils ──────────────────────────────────────────────────

pub fn b64url(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(A[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(A[n as usize & 63] as char);
        }
    }
    out
}

fn random_b64(n: usize) -> Option<String> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut buf)
        .ok()?;
    Some(b64url(&buf))
}

pub fn pkce_challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    b64url(&Sha256::digest(verifier.as_bytes()))
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("McpHub/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

/// Paramètre d'un en-tête WWW-Authenticate (`resource_metadata="..."`, `scope="..."`).
pub fn www_param(header: &str, key: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let pat = format!("{}=", key);
    let mut search = 0;
    while let Some(pos) = lower[search..].find(&pat) {
        let i = search + pos;
        let ok_boundary = i == 0 || matches!(lower.as_bytes()[i - 1], b' ' | b',');
        let rest = &header[i + pat.len()..];
        if ok_boundary {
            return if let Some(r) = rest.strip_prefix('"') {
                r.find('"').map(|e| r[..e].to_string())
            } else {
                Some(rest.split([',', ' ']).next().unwrap_or("").to_string())
            };
        }
        search = i + pat.len();
    }
    None
}

async fn get_json(client: &reqwest::Client, url: &str) -> Option<Value> {
    let r = client
        .get(url)
        .header("Accept", "application/json")
        .header("MCP-Protocol-Version", "2025-06-18")
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json::<Value>().await.ok()
}

/// HTTPS obligatoire (HTTP toléré seulement vers la machine locale).
pub fn secure_url(raw: &str) -> bool {
    match Url::parse(raw) {
        Ok(u) => match u.scheme() {
            "https" => true,
            "http" => matches!(
                u.host_str(),
                Some("localhost") | Some("127.0.0.1") | Some("[::1]")
            ),
            _ => false,
        },
        Err(_) => false,
    }
}

/// La ressource annoncée doit couvrir l'URL du serveur (RFC 9728 §3.3) : même origine et
/// préfixe de chemin. Sinon un serveur pourrait obtenir un jeton destiné à un autre service.
pub fn resource_matches(resource: &str, url: &str) -> bool {
    let (Ok(r), Ok(u)) = (Url::parse(resource), Url::parse(url)) else {
        return false;
    };
    origin(&r) == origin(&u) && u.path().starts_with(r.path().trim_end_matches('/'))
}

fn origin(u: &Url) -> String {
    match u.port() {
        Some(p) => format!("{}://{}:{}", u.scheme(), u.host_str().unwrap_or(""), p),
        None => format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")),
    }
}

/// Découvre le serveur d'autorisation et la ressource d'un serveur MCP.
pub async fn discover(
    url: &str,
    www_authenticate: Option<&str>,
) -> Result<(AuthServerMeta, Option<String>, Option<String>), String> {
    let client = http();
    let u = Url::parse(url).map_err(|e| format!("URL invalide : {}", e))?;
    let base = origin(&u);
    let path = u.path().trim_end_matches('/').to_string();

    let mut prm_urls = Vec::new();
    if let Some(h) = www_authenticate {
        if let Some(m) = www_param(h, "resource_metadata").filter(|m| secure_url(m)) {
            prm_urls.push(m);
        }
    }
    if !path.is_empty() {
        prm_urls.push(format!(
            "{}/.well-known/oauth-protected-resource{}",
            base, path
        ));
    }
    prm_urls.push(format!("{}/.well-known/oauth-protected-resource", base));

    let mut prm = None;
    for p in &prm_urls {
        if let Some(v) = get_json(&client, p).await {
            prm = Some(v);
            break;
        }
    }
    let mut scope = www_authenticate.and_then(|h| www_param(h, "scope"));
    let (issuer, resource) = match &prm {
        Some(v) => {
            let issuer = v
                .get("authorization_servers")
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .and_then(|s| s.as_str())
                .map(String::from)
                .unwrap_or_else(|| base.clone());
            if scope.is_none() {
                scope = v
                    .get("scopes_supported")
                    .and_then(|s| s.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|s| !s.is_empty());
            }
            let resource = v.get("resource").and_then(|r| r.as_str()).map(String::from);
            if let Some(r) = &resource {
                if !resource_matches(r, url) {
                    return Err(format!(
                        "ressource annoncee ({}) sans rapport avec {} : refuse",
                        r, url
                    ));
                }
            }
            (issuer, resource)
        }
        None => (base.clone(), None),
    };
    if !secure_url(&issuer) {
        return Err(format!(
            "serveur d'autorisation non HTTPS refuse : {}",
            issuer
        ));
    }

    let iu = Url::parse(&issuer).map_err(|e| format!("issuer invalide : {}", e))?;
    let ibase = origin(&iu);
    let ipath = iu.path().trim_end_matches('/').to_string();
    let mut meta_urls = Vec::new();
    if !ipath.is_empty() {
        meta_urls.push(format!(
            "{}/.well-known/oauth-authorization-server{}",
            ibase, ipath
        ));
        meta_urls.push(format!(
            "{}/.well-known/openid-configuration{}",
            ibase, ipath
        ));
        meta_urls.push(format!(
            "{}{}/.well-known/openid-configuration",
            ibase, ipath
        ));
    } else {
        meta_urls.push(format!("{}/.well-known/oauth-authorization-server", ibase));
        meta_urls.push(format!("{}/.well-known/openid-configuration", ibase));
    }
    for m in &meta_urls {
        if let Some(v) = get_json(&client, m).await {
            let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
            if let (Some(a), Some(t)) = (get("authorization_endpoint"), get("token_endpoint")) {
                let reg = get("registration_endpoint");
                let auth_methods: Vec<String> = v
                    .get("token_endpoint_auth_methods_supported")
                    .and_then(|m| m.as_array())
                    .map(|m| {
                        m.iter()
                            .filter_map(|x| x.as_str())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                if !secure_url(&a)
                    || !secure_url(&t)
                    || reg.as_deref().is_some_and(|r| !secure_url(r))
                {
                    return Err("points d'acces OAuth non HTTPS refuses".into());
                }
                return Ok((
                    AuthServerMeta {
                        issuer: get("issuer").unwrap_or_else(|| issuer.clone()),
                        authorization_endpoint: a,
                        token_endpoint: t,
                        registration_endpoint: reg,
                        token_endpoint_auth_methods_supported: auth_methods,
                    },
                    resource,
                    scope,
                ));
            }
        }
    }
    // Ancienne spec (2025-03-26) : chemins par défaut sur l'origine.
    Ok((
        AuthServerMeta {
            issuer: ibase.clone(),
            authorization_endpoint: format!("{}/authorize", ibase),
            token_endpoint: format!("{}/token", ibase),
            registration_endpoint: Some(format!("{}/register", ibase)),
            token_endpoint_auth_methods_supported: Vec::new(),
        },
        resource,
        scope,
    ))
}

/// Méthode d'authentification du client à demander : client public (`none`) si le serveur
/// l'accepte ou ne dit rien, sinon la première méthode à secret qu'il accepte.
fn client_auth_method(meta: &AuthServerMeta) -> &'static str {
    let supported = &meta.token_endpoint_auth_methods_supported;
    ["none", "client_secret_basic", "client_secret_post"]
        .into_iter()
        .find(|m| supported.is_empty() || supported.iter().any(|s| s == m))
        .unwrap_or("none")
}

async fn register(meta: &AuthServerMeta) -> Result<ClientInfo, String> {
    let endpoint = meta
        .registration_endpoint
        .clone()
        .ok_or("le serveur n'accepte pas l'enregistrement dynamique de client")?;
    let auth_method = client_auth_method(meta);
    let body = serde_json::json!({
        "client_name": "McpHub",
        "redirect_uris": [redirect_uri()],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": auth_method,
    });
    let r = http()
        .post(&endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("enregistrement du client : {}", e))?;
    let status = r.status();
    let v: Value = r
        .json()
        .await
        .map_err(|e| format!("enregistrement du client : {}", e))?;
    if !status.is_success() {
        return Err(format!(
            "enregistrement du client refuse ({}) : {}",
            status, v
        ));
    }
    Ok(ClientInfo {
        client_id: v
            .get("client_id")
            .and_then(|x| x.as_str())
            .ok_or("client_id absent")?
            .to_string(),
        client_secret: v
            .get("client_secret")
            .and_then(|x| x.as_str())
            .map(String::from),
        token_endpoint_auth_method: v
            .get("token_endpoint_auth_method")
            .and_then(|x| x.as_str())
            .map(String::from)
            .or_else(|| (auth_method != "none").then(|| auth_method.to_string())),
        redirect_uri: Some(redirect_uri()),
    })
}

fn parse_tokens(v: &Value, previous_refresh: Option<String>) -> Result<Tokens, String> {
    let access = v
        .get("access_token")
        .and_then(|x| x.as_str())
        .ok_or_else(|| {
            format!(
                "reponse sans access_token : {}",
                crate::redaction::redact_text(&v.to_string())
            )
        })?;
    Ok(Tokens {
        access_token: access.to_string(),
        refresh_token: v
            .get("refresh_token")
            .and_then(|x| x.as_str())
            .map(String::from)
            .or(previous_refresh),
        expires_at: v
            .get("expires_in")
            .and_then(|x| x.as_u64())
            .map(|s| now_ms() + s * 1000),
        scope: v.get("scope").and_then(|x| x.as_str()).map(String::from),
        refresh_refused: None,
    })
}

/// Commande qui refait la connexion d'un serveur (ou d'une instance de tenant).
fn login_command(server: &str) -> String {
    match crate::tenant::split_instance(server) {
        Some((base, tenant)) => format!("McpHub oauth login {} --tenant {}", base, tenant),
        None => format!("McpHub oauth login {}", server),
    }
}

/// Codes OAuth d'un refus du jeton ou du client lui-même (RFC 6749, section 5.2).
const DEFINITIVE_REFUSALS: [&str; 3] = ["invalid_grant", "invalid_client", "unauthorized_client"];

/// Refus du jeton lui-même : un 400 ou 401 qui le dit par son code. Un autre 400
/// (`invalid_request`, `invalid_scope`), un 429, un 5xx ou une panne réseau passent.
fn refusal_is_definitive(error: &str) -> bool {
    (error.starts_with("jeton refuse (400") || error.starts_with("jeton refuse (401"))
        && DEFINITIVE_REFUSALS.iter().any(|code| error.contains(code))
}

/// Motif court d'un refus (`invalid_grant`), sans le corps de la réponse.
fn refusal_reason(error: &str) -> String {
    DEFINITIVE_REFUSALS
        .into_iter()
        .find(|code| error.contains(code))
        .unwrap_or("refus")
        .to_string()
}

async fn token_request(
    meta: &AuthServerMeta,
    client: &ClientInfo,
    mut form: Vec<(&str, String)>,
) -> Result<Value, String> {
    let mut req = http()
        .post(&meta.token_endpoint)
        .header("Accept", "application/json");
    let basic = client.client_secret.is_some()
        && client.token_endpoint_auth_method.as_deref() != Some("client_secret_post");
    if basic {
        req = req.basic_auth(&client.client_id, client.client_secret.as_deref());
    } else {
        form.push(("client_id", client.client_id.clone()));
        if let Some(sec) = &client.client_secret {
            form.push(("client_secret", sec.clone()));
        }
    }
    let r = req
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("serveur de jetons : {}", e))?;
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!(
            "jeton refuse ({}) : {}",
            status,
            crate::redaction::redact_text(&text.chars().take(300).collect::<String>())
        ));
    }
    Ok(v)
}

/// Jeton d'accès valide (rafraîchi si besoin). `None` = connexion requise.
pub async fn access_token(server: &str, url: &str) -> Result<Option<String>, String> {
    let lock = server_lock(server);
    let _g = lock.lock().await;
    let Some(s) = load(server) else {
        return Ok(None);
    };
    if !same_target(&s.url, url) {
        // Jeton émis pour une autre adresse : ne jamais l'envoyer ailleurs.
        return Ok(None);
    }
    let Some(tokens) = s.tokens.clone() else {
        return Ok(None);
    };
    if is_fresh(&tokens) {
        return Ok(Some(tokens.access_token));
    }
    let _shared = cross_process_lock(server).await?;
    let Some(mut s) = load_shared(server) else {
        return Ok(None);
    };
    if !same_target(&s.url, url) {
        return Ok(None);
    }
    let Some(tokens) = s.tokens.clone() else {
        return Ok(None);
    };
    if is_fresh(&tokens) {
        return Ok(Some(tokens.access_token));
    }
    refresh_locked(server, url, &mut s).await.map(Some)
}

/// Rafraîchit après un 401 (jeton révoqué avant son expiration annoncée). Si un autre
/// processus a déjà remplacé le jeton refusé, on reprend le sien sans renouveler.
pub async fn force_refresh(
    server: &str,
    url: &str,
    rejected: Option<&str>,
) -> Result<Option<String>, String> {
    let lock = server_lock(server);
    let _g = lock.lock().await;
    let _shared = cross_process_lock(server).await?;
    let Some(mut s) = load_shared(server) else {
        return Ok(None);
    };
    if !same_target(&s.url, url) {
        return Ok(None);
    }
    let Some(tokens) = s.tokens.clone() else {
        return Ok(None);
    };
    if replaced_since(rejected, &tokens) {
        return Ok(Some(tokens.access_token));
    }
    if tokens.refresh_token.is_none() {
        return Ok(None);
    }
    refresh_locked(server, url, &mut s).await.map(Some)
}

fn same_target(stored: &str, url: &str) -> bool {
    stored.trim_end_matches('/') == url.trim_end_matches('/')
}

async fn refresh_locked(server: &str, url: &str, s: &mut Stored) -> Result<String, String> {
    let tokens = s.tokens.clone().ok_or("aucun jeton")?;
    if let Some(reason) = &tokens.refresh_refused {
        // Déjà refusé : le présenter encore ne sert à rien et peut faire révoquer la session.
        return Err(format!(
            "jeton refuse (deja refuse : {}) : connexion a refaire, {}",
            reason,
            login_command(server)
        ));
    }
    let refresh = tokens
        .refresh_token
        .clone()
        .ok_or("jeton expire et pas de refresh_token")?;
    let client = s.client.clone().ok_or("client OAuth inconnu")?;
    if s.meta.is_none() {
        let (meta, resource, scope) = discover(url, None).await?;
        s.meta = Some(meta);
        s.resource = s.resource.clone().or(resource);
        s.scope = s.scope.clone().or(scope);
    }
    let meta = s.meta.clone().unwrap_or_default();
    let refresh_form = |refresh: &str| {
        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh.to_string()),
        ];
        if let Some(r) = &s.resource {
            form.push(("resource", r.clone()));
        }
        form
    };
    let (v, refresh) = match token_request(&meta, &client, refresh_form(&refresh)).await {
        Ok(v) => (v, refresh),
        Err(refused) => {
            // Un processus qui ne prend pas encore le verrou (ancienne version) a pu
            // renouveler pendant ce temps : on reprend le jeton enregistré, une fois.
            let latest = load_shared(server).and_then(|stored| stored.tokens);
            match recovery_after_refusal(&refresh, latest.as_ref()) {
                Recovery::UseStored(access) => {
                    s.tokens = latest;
                    return Ok(access);
                }
                Recovery::RetryWith(next) => {
                    match token_request(&meta, &client, refresh_form(&next)).await {
                        Ok(v) => (v, next),
                        Err(refused) => return Err(remember_refusal(server, s, refused)),
                    }
                }
                Recovery::GiveUp => return Err(remember_refusal(server, s, refused)),
            }
        }
    };
    let new = parse_tokens(&v, Some(refresh))?;
    let access = new.access_token.clone();
    s.tokens = Some(new);
    save(server, s)?;
    eprintln!("[McpHub][OAUTH] {} : jeton rafraichi", server);
    Ok(access)
}

/// Après un refus du serveur de jetons : un refus définitif est enregistré avec le jeton (pour
/// `oauth status` et pour ne plus le présenter), et l'erreur dit comment refaire la connexion.
fn remember_refusal(server: &str, s: &mut Stored, refused: String) -> String {
    if !refusal_is_definitive(&refused) {
        return refused;
    }
    if let Some(tokens) = s.tokens.as_mut() {
        tokens.refresh_refused = Some(refusal_reason(&refused));
        if let Err(e) = save(server, s) {
            eprintln!(
                "[McpHub][OAUTH] {} : refus du jeton non enregistre : {}",
                server, e
            );
        }
    }
    eprintln!(
        "[McpHub][OAUTH] {} : jeton de rafraichissement refuse, connexion a refaire",
        server
    );
    format!(
        "{} ; connexion a refaire : {}",
        refused,
        login_command(server)
    )
}

fn server_lock(server: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static L: OnceLock<Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(server.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

// ─── Connexion interactive ───────────────────────────────────

type CallbackResult = Result<String, String>;

fn pending(
) -> std::sync::MutexGuard<'static, HashMap<String, tokio::sync::oneshot::Sender<CallbackResult>>> {
    static P: OnceLock<Mutex<HashMap<String, tokio::sync::oneshot::Sender<CallbackResult>>>> =
        OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Appelé par la route /oauth/callback du démon. Retourne vrai si l'état était attendu.
pub fn complete_callback(state: &str, result: CallbackResult) -> bool {
    match pending().remove(state) {
        Some(tx) => tx.send(result).is_ok(),
        None => false,
    }
}

/// Adresse de retour recopiée à la main (client à distance : son navigateur n'atteint pas
/// localhost:24680 et affiche une erreur dont l'adresse contient le code). Renvoie l'état et
/// le résultat à transmettre à `complete_callback`.
pub fn parse_pasted_callback(raw: &str) -> Result<(String, CallbackResult), String> {
    let u = Url::parse(raw.trim())
        .map_err(|_| "adresse illisible : coller l'adresse complete de la page".to_string())?;
    if u.path() != CALLBACK_PATH {
        return Err(format!(
            "ce n'est pas une adresse de retour McpHub ({}...)",
            CALLBACK_PATH
        ));
    }
    let param = |k: &str| {
        u.query_pairs()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.into_owned())
    };
    let state = param("state").ok_or("adresse sans state")?;
    match (param("code"), param("error")) {
        (Some(code), _) => Ok((state, Ok(code))),
        (None, Some(e)) => Ok((state, Err(e))),
        (None, None) => Err("adresse sans code ni erreur".into()),
    }
}

/// Connexion complète dans le navigateur. Bloque jusqu'au retour (5 minutes au plus).
fn logins_in_progress() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    static S: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

struct LoginGuard(String);
impl Drop for LoginGuard {
    fn drop(&mut self) {
        logins_in_progress().remove(&self.0);
    }
}

/// Connexion préparée : page d'autorisation à ouvrir, puis attente du retour.
pub struct PreparedLogin {
    server: String,
    url: String,
    pub auth_url: String,
    state: String,
    verifier: String,
    meta: AuthServerMeta,
    client: ClientInfo,
    resource: Option<String>,
    scope: Option<String>,
    rx: tokio::sync::oneshot::Receiver<CallbackResult>,
    _login: LoginGuard,
}

/// Navigateur où s'ouvrent les pages de connexion (`settings.oauthBrowser`) : sans réglage, le
/// navigateur par défaut, qui choisit lui-même l'instance quand deux tournent (deux Brave, l'un pour
/// soi, l'autre pour le travail) et peut tomber sur un compte qui n'est pas le bon.
#[derive(Debug, Clone, PartialEq)]
pub struct LoginBrowser {
    /// macOS : nom ou chemin de l'application (`open -a`), « Brave Browser ».
    pub app: String,
    /// Dossier de profil de l'instance voulue (`--user-data-dir`), None = son dossier par défaut.
    pub data_dir: Option<String>,
}

impl LoginBrowser {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let app = v
            .get("app")
            .and_then(|a| a.as_str())
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .ok_or("settings.oauthBrowser.app : nom de l'application requis (\"Brave Browser\")")?;
        let data_dir = match v.get("dataDir") {
            None | Some(Value::Null) => None,
            Some(Value::String(d)) if !d.trim().is_empty() => Some(expand_home(d.trim())),
            Some(_) => {
                return Err("settings.oauthBrowser.dataDir doit etre un chemin de dossier".into())
            }
        };
        Ok(Self {
            app: app.to_string(),
            data_dir,
        })
    }

    /// Pour les messages : « Brave Browser » ou « Brave Browser (/chemin/du/profil) ».
    pub fn label(&self) -> String {
        match &self.data_dir {
            Some(d) => format!("{} ({})", self.app, d),
            None => self.app.clone(),
        }
    }
}

fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

/// Les arguments de `open` pour la page de connexion : `-g` l'ouvre sans faire passer le navigateur
/// devant, pour ne pas prendre l'ecran de la personne en plein travail. Elle va sur l'onglet quand elle veut.
/// Avec un navigateur choisi, `-n` lance un second processus de l'application sur le dossier de
/// profil voulu : Chromium passe la page à l'instance qui tient déjà ce dossier, puis ce processus
/// s'arrête (ou devient cette instance si elle ne tournait pas).
#[cfg(any(target_os = "macos", test))]
fn background_open_args(auth_url: &str, browser: Option<&LoginBrowser>) -> Vec<String> {
    let Some(b) = browser else {
        return vec!["-g".into(), auth_url.into()];
    };
    let mut args: Vec<String> = vec![
        "-g".into(),
        "-n".into(),
        "-a".into(),
        b.app.clone(),
        "--args".into(),
    ];
    if let Some(d) = &b.data_dir {
        args.push(format!("--user-data-dir={}", d));
    }
    args.push(auth_url.into());
    args
}

/// Le navigateur réglé pour les connexions, relu dans `config.json` à chaque connexion (ce seul
/// réglage). Un réglage illisible est une erreur : retomber sur le navigateur par défaut ouvrirait
/// la page dans l'instance qu'on voulait justement éviter.
pub fn login_browser() -> Result<Option<LoginBrowser>, String> {
    let path = crate::config::dedicated_config_path();
    let raw = crate::config::read_raw(&path)
        .map_err(|e| format!("config illisible, navigateur de connexion inconnu : {}", e))?;
    match raw
        .as_ref()
        .and_then(|r| r.get("settings"))
        .and_then(|s| s.get("oauthBrowser"))
    {
        None | Some(Value::Null) => Ok(None),
        Some(b) => LoginBrowser::from_json(b).map(Some),
    }
}

/// Où la page de connexion a été ouverte, pour les messages.
pub fn login_browser_label(browser: Option<&LoginBrowser>) -> String {
    browser
        .map(LoginBrowser::label)
        .unwrap_or_else(|| "le navigateur par defaut".into())
}

/// Ouvre la page de connexion en arrière-plan, dans le navigateur réglé.
fn open_login_page(server: &str, auth_url: &str, browser: Option<&LoginBrowser>) {
    eprintln!(
        "[McpHub][OAUTH] {} : connexion ouverte en arriere-plan dans {}",
        server,
        login_browser_label(browser)
    );
    #[cfg(target_os = "macos")]
    if let Err(e) = std::process::Command::new("/usr/bin/open")
        .args(background_open_args(auth_url, browser))
        .spawn()
    {
        eprintln!("[McpHub][OAUTH] {} : navigateur non ouvert : {}", server, e);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = auth_url; // Returned to the authenticated caller, never sent to stderr.
}

/// Connexion lancée : l'adresse de la page (pour l'ouvrir ailleurs si besoin) et l'attente du
/// retour, à lancer en tâche de fond.
pub struct StartedLogin {
    pub auth_url: String,
    /// Le navigateur réglé où la page a été ouverte, None = celui par défaut.
    pub opened_in: Option<String>,
    pub done: std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>,
}

/// Prépare la connexion, ouvre la page dans le navigateur réglé et rend son adresse aussitôt.
pub async fn start_login(
    server: &str,
    url: &str,
    www_authenticate: Option<&str>,
) -> Result<StartedLogin, String> {
    let browser = tokio::task::spawn_blocking(login_browser)
        .await
        .map_err(|e| e.to_string())??;
    let prepared = prepare_login(server, url, www_authenticate).await?;
    open_login_page(server, &prepared.auth_url, browser.as_ref());
    Ok(StartedLogin {
        auth_url: prepared.auth_url.clone(),
        opened_in: browser.as_ref().map(LoginBrowser::label),
        done: Box::pin(finish_login(prepared)),
    })
}

/// Prépare la connexion sans ouvrir de navigateur (tenants : la page doit s'ouvrir dans le
/// profil de navigateur du client, pas dans celui connecté aux comptes McpHub).
pub async fn prepare_login(
    server: &str,
    url: &str,
    www_authenticate: Option<&str>,
) -> Result<PreparedLogin, String> {
    // Une seule connexion à la fois par serveur, et sans bloquer ses appels en attendant le
    // navigateur (le verrou du serveur n'est pris qu'à l'enregistrement final).
    if !logins_in_progress().insert(server.to_string()) {
        return Err("une connexion est deja en cours pour ce serveur".into());
    }
    let login = LoginGuard(server.to_string());
    let (meta, resource, scope) = discover(url, www_authenticate).await?;
    let stored = load(server).unwrap_or_default();
    let reuse = stored.client.as_ref().filter(|c| {
        c.redirect_uri.as_deref() == Some(redirect_uri().as_str())
            && stored
                .meta
                .as_ref()
                .map(|m| m.issuer == meta.issuer)
                .unwrap_or(false)
    });
    let client = match reuse {
        Some(c) => c.clone(),
        None => register(&meta).await?,
    };
    let verifier = random_b64(48).ok_or("source aleatoire indisponible")?;
    let state = random_b64(24).ok_or("source aleatoire indisponible")?;
    if !secure_url(&meta.authorization_endpoint) {
        return Err("page de connexion non HTTPS refusee".into());
    }
    // Scopes recommandés pour les services connus (Cloudflare n'annonce que la lecture).
    let scope = crate::connectors::oauth_scope(url)
        .map(String::from)
        .or(scope)
        .or(stored.scope);
    let mut auth = Url::parse(&meta.authorization_endpoint).map_err(|e| e.to_string())?;
    {
        let mut q = auth.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client.client_id)
            .append_pair("redirect_uri", &redirect_uri())
            .append_pair("code_challenge", &pkce_challenge(&verifier))
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state);
        if let Some(sc) = scope.as_ref() {
            q.append_pair("scope", sc);
        }
        if let Some(r) = &resource {
            q.append_pair("resource", r);
        }
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    pending().insert(state.clone(), tx);
    Ok(PreparedLogin {
        server: server.to_string(),
        url: url.to_string(),
        auth_url: auth.to_string(),
        state,
        verifier,
        meta,
        client,
        resource,
        scope,
        rx,
        _login: login,
    })
}

/// Attend le retour du navigateur (5 minutes au plus) et enregistre les jetons.
pub async fn finish_login(p: PreparedLogin) -> Result<(), String> {
    let server = p.server.as_str();
    let code = match tokio::time::timeout(std::time::Duration::from_secs(300), p.rx).await {
        Ok(Ok(Ok(code))) => code,
        Ok(Ok(Err(e))) => return Err(format!("connexion refusee : {}", e)),
        _ => {
            pending().remove(&p.state);
            return Err("connexion non terminee dans les 5 minutes".into());
        }
    };
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code),
        ("redirect_uri", redirect_uri()),
        ("code_verifier", p.verifier),
    ];
    if let Some(r) = &p.resource {
        form.push(("resource", r.clone()));
    }
    let v = token_request(&p.meta, &p.client, form).await?;
    let lock = server_lock(server);
    let _g = lock.lock().await;
    let mut stored = load(server).unwrap_or_default();
    stored.url = p.url.clone();
    stored.tokens = Some(parse_tokens(&v, None)?);
    stored.client = Some(p.client);
    stored.meta = Some(p.meta);
    stored.resource = p.resource;
    stored.scope = p.scope;
    save(server, &stored)?;
    eprintln!("[McpHub][OAUTH] {} : connecte", server);
    Ok(())
}

// ─── Import depuis mcp-remote ────────────────────────────────

/// Reprend client et jetons de mcp-remote (~/.mcp-auth/mcp-remote-*/<md5(url)>_*.json).
pub fn import_mcp_remote(server: &str, url: &str) -> Result<bool, String> {
    use md5::{Digest, Md5};
    let hash: String = Md5::digest(url.as_bytes())
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    let root = dirs::home_dir()
        .ok_or("dossier personnel introuvable")?
        .join(".mcp-auth");
    let mut dirs_found: Vec<_> = std::fs::read_dir(&root)
        .map_err(|e| format!("{} : {}", root.display(), e))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("mcp-remote"))
        })
        .collect();
    // Les plus récents d'abord.
    dirs_found.sort_by_key(|p| {
        std::cmp::Reverse(
            std::fs::metadata(p.join(format!("{}_tokens.json", hash)))
                .and_then(|m| m.modified())
                .ok(),
        )
    });
    for dir in dirs_found {
        let tok_path = dir.join(format!("{}_tokens.json", hash));
        let cli_path = dir.join(format!("{}_client_info.json", hash));
        let (Ok(tok), Ok(cli)) = (
            std::fs::read_to_string(&tok_path),
            std::fs::read_to_string(&cli_path),
        ) else {
            continue;
        };
        let tv: Value = serde_json::from_str(&tok).map_err(|e| e.to_string())?;
        let cv: Value = serde_json::from_str(&cli).map_err(|e| e.to_string())?;
        let mut tokens = parse_tokens(&tv, None)?;
        if let Some(e) = tv.get("expires_at").and_then(|x| x.as_u64()) {
            tokens.expires_at = Some(e);
        }
        let client = ClientInfo {
            client_id: cv
                .get("client_id")
                .and_then(|x| x.as_str())
                .ok_or("client_id absent")?
                .to_string(),
            client_secret: cv
                .get("client_secret")
                .and_then(|x| x.as_str())
                .map(String::from),
            token_endpoint_auth_method: cv
                .get("token_endpoint_auth_method")
                .and_then(|x| x.as_str())
                .map(String::from),
            redirect_uri: cv
                .get("redirect_uris")
                .and_then(|x| x.as_array())
                .and_then(|a| a.first())
                .and_then(|x| x.as_str())
                .map(String::from),
        };
        let stored = Stored {
            url: url.to_string(),
            scope: tv
                .get("requested_scope")
                .and_then(|x| x.as_str())
                .map(String::from),
            client: Some(client),
            tokens: Some(tokens),
            ..Default::default()
        };
        save(server, &stored)?;
        return Ok(true);
    }
    Ok(false)
}

// ─── Commande `McpHub oauth` ─────────────────────────────────

/// `McpHub oauth status|login|logout --tenant ID [SERVEUR]`.
async fn tenant_cli(tenant: &str, args: &[String]) -> i32 {
    let tenants = match crate::tenant::load_from(&crate::tenant::projects_path()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    let Some(def) = tenants.get(tenant) else {
        eprintln!("tenant {} inconnu", tenant);
        return 1;
    };
    let sub = args.first().map(|s| s.as_str()).unwrap_or("status");
    if sub == "status" {
        for server in def.credentials.keys() {
            let instance = crate::tenant::instance_name(server, tenant);
            let state = load(&instance)
                .map(|s| describe(&instance, &s))
                .unwrap_or_else(|| "pas de jeton OAuth".into());
            println!("{:24} {}", server, state);
        }
        return 0;
    }
    let Some(server) = args.get(1) else {
        eprintln!("Usage : McpHub oauth {} --tenant {} SERVEUR", sub, tenant);
        return 2;
    };
    if !def.owns(server) {
        eprintln!(
            "{} n'est pas un serveur du tenant {} (credentials dans projects.json)",
            server, tenant
        );
        return 1;
    }
    let instance = crate::tenant::instance_name(server, tenant);
    let token = crate::dashboard::get_auth_token();
    let body = serde_json::json!({ "server": server, "tenant": tenant });
    match sub {
        "login" => {
            let url = format!(
                "http://127.0.0.1:{}/api/oauth/login",
                crate::instance::port()
            );
            let r = reqwest::Client::new()
                .post(&url)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await;
            let auth_url = match r {
                Ok(r) if r.status().is_success() => r
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(String::from)),
                Ok(r) => {
                    eprintln!(
                        "Refuse par le demon : {}",
                        r.text().await.unwrap_or_default()
                    );
                    return 1;
                }
                Err(e) => {
                    eprintln!(
                        "Demon McpHub injoignable ({}). Il doit tourner (McpHub install).",
                        e
                    );
                    return 1;
                }
            };
            let Some(auth_url) = auth_url else {
                eprintln!("Reponse du demon sans adresse de connexion.");
                return 1;
            };
            println!("Connexion de {} pour le tenant {}.", server, tenant);
            println!(
                "Ouvrir cette adresse dans un profil de navigateur connecte au compte du CLIENT"
            );
            println!(
                "(pas celui de vos propres comptes), puis autoriser :\n\n{}\n",
                auth_url
            );
            println!("En attente (5 min max)...");
            let before = load(&instance)
                .and_then(|s| s.tokens)
                .map(|t| t.access_token);
            for _ in 0..150 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                cache().remove(instance.as_str());
                let now = load(&instance)
                    .and_then(|s| s.tokens)
                    .map(|t| t.access_token);
                if now.is_some() && now != before {
                    println!(
                        "{} : connecte pour le tenant {} (jetons dans son coffre).",
                        server, tenant
                    );
                    return 0;
                }
            }
            eprintln!("Pas de connexion terminee. Voir : McpHub logs");
            1
        }
        "logout" => {
            let url = format!(
                "http://127.0.0.1:{}/api/oauth/logout",
                crate::instance::port()
            );
            let via_daemon = reqwest::Client::new()
                .post(&url)
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false);
            match (via_daemon, forget(&instance)) {
                (_, Err(e)) => {
                    eprintln!("{}", e);
                    1
                }
                (true, _) | (_, Ok(true)) => {
                    println!("{} : deconnecte pour le tenant {}.", server, tenant);
                    0
                }
                (false, Ok(false)) => {
                    println!("{} : aucun jeton pour le tenant {}.", server, tenant);
                    0
                }
            }
        }
        _ => {
            eprintln!("Avec --tenant : status, login SERVEUR, logout SERVEUR");
            2
        }
    }
}

fn remote_servers() -> Vec<(String, crate::config::ServerConfig)> {
    let cfg = crate::config::auto_detect();
    let mut v: Vec<_> = cfg
        .servers
        .into_iter()
        .filter(|(_, s)| s.url.is_some())
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn describe(server: &str, s: &Stored) -> String {
    match &s.tokens {
        None => "pas de jeton".into(),
        Some(t) if t.refresh_refused.is_some() && !t.expires_at.is_none_or(|e| e > now_ms()) => {
            format!(
                "connexion a refaire : rafraichissement refuse ({}), {}",
                t.refresh_refused.as_deref().unwrap_or_default(),
                login_command(server)
            )
        }
        Some(t) => {
            let exp = match t.expires_at {
                Some(e) if e > now_ms() => format!("expire dans {} min", (e - now_ms()) / 60_000),
                Some(_) => "expire (sera rafraichi)".into(),
                None => "sans expiration".into(),
            };
            format!(
                "connecte, {}{}",
                exp,
                match (&t.refresh_refused, &t.refresh_token) {
                    (Some(_), _) => ", rafraichissement refuse (a refaire a l'expiration)",
                    (None, Some(_)) => ", rafraichissable",
                    (None, None) => "",
                }
            )
        }
    }
}

/// Recherche les arguments d'un serveur mcp-remote dans la config brute : (url, en-têtes).
fn mcp_remote_args(args: &[Value]) -> Option<(String, Vec<(String, String)>)> {
    let strs: Vec<&str> = args.iter().filter_map(|a| a.as_str()).collect();
    if !strs.iter().any(|a| a.contains("mcp-remote")) {
        return None;
    }
    // Options de mcp-remote que McpHub ne reproduit pas : on ne migre pas ce serveur.
    if strs
        .iter()
        .any(|a| a.starts_with("--") && *a != "--header" && !a.starts_with("--header="))
    {
        eprintln!(
            "[McpHub] migration ignoree : options mcp-remote non prises en charge ({})",
            strs.join(" ")
        );
        return None;
    }
    let url = strs
        .iter()
        .find(|a| a.starts_with("http://") || a.starts_with("https://"))?
        .to_string();
    let mut headers = Vec::new();
    let mut i = 0;
    while i < strs.len() {
        if strs[i] == "--header" {
            if let Some(h) = strs.get(i + 1) {
                if let Some((k, v)) = h.split_once(':') {
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    Some((url, headers))
}

/// Connexion interactive d'un serveur par le démon (onglet du navigateur en arrière-plan),
/// attendue 5 minutes au plus.
async fn login_one(server: &str) -> i32 {
    let token = crate::dashboard::get_auth_token();
    let url = format!(
        "http://127.0.0.1:{}/api/oauth/login",
        crate::instance::port()
    );
    let r = reqwest::Client::new()
        .post(&url)
        .bearer_auth(token)
        .json(&serde_json::json!({ "server": server }))
        .send()
        .await;
    match r {
        Ok(r) if r.status().is_success() => {
            let started = r.json::<Value>().await.unwrap_or(Value::Null);
            let opened_in = started
                .get("openedIn")
                .and_then(|v| v.as_str())
                .unwrap_or("le navigateur par defaut");
            println!(
                "Connexion ouverte en arriere-plan dans {} pour {}. En attente (5 min max)...",
                opened_in, server
            );
            if let Some(page) = started.get("url").and_then(|v| v.as_str()) {
                println!(
                    "Pour l'ouvrir dans un autre navigateur ou un autre compte : {}",
                    page
                );
            }
            let before = load(server).and_then(|s| s.tokens).map(|t| t.access_token);
            for _ in 0..150 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                cache().remove(server);
                let now = load(server).and_then(|s| s.tokens).map(|t| t.access_token);
                if now.is_some() && now != before {
                    println!("{} : connecte.", server);
                    return 0;
                }
            }
            eprintln!("Pas de connexion terminee. Voir : McpHub logs");
            1
        }
        Ok(r) => {
            eprintln!(
                "Refuse par le demon : {}",
                r.text().await.unwrap_or_default()
            );
            1
        }
        Err(e) => {
            eprintln!(
                "Demon McpHub injoignable ({}). Il doit tourner (McpHub install).",
                e
            );
            1
        }
    }
}

/// Ce que `login --expired` fait d'un serveur OAuth.
#[derive(Debug, PartialEq)]
enum Renewal {
    /// Jeton valable, ou renouvelé à l'instant.
    Fine,
    /// Connexion morte : à refaire dans le navigateur.
    Redo(String),
    /// Jamais connecté : `login --expired` n'ouvre pas de connexion qu'on n'a pas demandée.
    NeverConnected,
    /// Le serveur d'autorisation ne répond pas comme il faut (429, 5xx, réseau) : réessayer plus tard.
    Unreachable(String),
}

async fn renewal(server: &str, url: &str) -> Renewal {
    let Some(tokens) = load(server).and_then(|s| s.tokens) else {
        return Renewal::NeverConnected;
    };
    if let Some(reason) = &tokens.refresh_refused {
        return Renewal::Redo(format!("rafraichissement refuse ({})", reason));
    }
    if is_fresh(&tokens) {
        return Renewal::Fine;
    }
    if tokens.refresh_token.is_none() {
        return Renewal::Redo("expire, sans jeton de rafraichissement".into());
    }
    // Un jeton expiré se renouvelle peut-être encore : on essaie avant d'ouvrir le navigateur.
    match access_token(server, url).await {
        Ok(Some(_)) => Renewal::Fine,
        Ok(None) => Renewal::Redo("jeton pour une autre adresse".into()),
        Err(e) if refusal_is_definitive(&e) => {
            let reason = load(server)
                .and_then(|s| s.tokens)
                .and_then(|t| t.refresh_refused)
                .unwrap_or_else(|| refusal_reason(&e));
            Renewal::Redo(format!("rafraichissement refuse ({})", reason))
        }
        Err(e) => Renewal::Unreachable(e),
    }
}

/// `McpHub oauth login --expired` : refait, une par une, les connexions OAuth mortes.
async fn login_expired(dry_run: bool) -> i32 {
    let mut redo = Vec::new();
    for (name, sc) in remote_servers() {
        if !sc.oauth {
            continue;
        }
        let Some(url) = sc.url.as_deref() else {
            continue;
        };
        match renewal(&name, url).await {
            Renewal::Fine => {}
            Renewal::Redo(why) => {
                println!("{:24} a refaire : {}", name, why);
                redo.push(name);
            }
            Renewal::NeverConnected => {
                println!("{:24} jamais connecte : McpHub oauth login {}", name, name)
            }
            Renewal::Unreachable(e) => println!(
                "{:24} serveur de jetons injoignable, reessayer plus tard : {}",
                name, e
            ),
        }
    }
    if redo.is_empty() {
        println!("Aucune connexion OAuth a refaire.");
        return 0;
    }
    if dry_run {
        println!(
            "{} connexion(s) a refaire (--dry-run : rien n'est ouvert).",
            redo.len()
        );
        return 0;
    }
    let mut failed = Vec::new();
    for (i, server) in redo.iter().enumerate() {
        println!("[{}/{}] {}", i + 1, redo.len(), server);
        if login_one(server).await != 0 {
            failed.push(server.as_str());
        }
    }
    if failed.is_empty() {
        println!("{} connexion(s) refaite(s).", redo.len());
        0
    } else {
        eprintln!("Pas refaite(s) : {}", failed.join(", "));
        1
    }
}

pub async fn run_cli(args: &[String]) -> i32 {
    // `--tenant ID` : jetons du coffre de ce tenant.
    let (scope, args) = match crate::tenant::take_tenant_flag(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{}", e);
            return 2;
        }
    };
    if let crate::vault::Scope::Tenant(tenant) = &scope {
        return tenant_cli(tenant, &args).await;
    }
    let args = args.as_slice();
    match args.first().map(|s| s.as_str()).unwrap_or("status") {
        "status" => {
            let servers = remote_servers();
            if servers.is_empty() {
                println!("Aucun serveur distant natif (url) dans la config.");
            }
            for (name, sc) in servers {
                let state = if !sc.oauth {
                    "en-tetes fixes (pas d'OAuth)".to_string()
                } else {
                    load(&name)
                        .map(|s| describe(&name, &s))
                        .unwrap_or_else(|| "non connecte : McpHub oauth login".into())
                };
                println!("{:24} {}", name, state);
            }
            0
        }
        "login" if args.get(1).map(String::as_str) == Some("--expired") => {
            login_expired(args.iter().any(|a| a == "--dry-run")).await
        }
        "login" => {
            let Some(server) = args.get(1) else {
                eprintln!("Usage : McpHub oauth login SERVEUR | login --expired [--dry-run]");
                return 2;
            };
            login_one(server).await
        }
        "logout" => {
            let Some(server) = args.get(1) else {
                eprintln!("Usage : McpHub oauth logout SERVEUR");
                return 2;
            };
            // Passe par le démon pour qu'il oublie aussi sa copie en mémoire.
            let token = crate::dashboard::get_auth_token();
            let url = format!(
                "http://127.0.0.1:{}/api/oauth/logout",
                crate::instance::port()
            );
            let via_daemon = reqwest::Client::new()
                .post(&url)
                .bearer_auth(token)
                .json(&serde_json::json!({ "server": server }))
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false);
            let local = forget(server);
            match (via_daemon, local) {
                (_, Err(e)) => {
                    eprintln!("{}", e);
                    1
                }
                (true, _) | (_, Ok(true)) => {
                    println!("{} : deconnecte (jetons supprimes du Trousseau).", server);
                    0
                }
                (false, Ok(false)) => {
                    println!("{} : aucun jeton.", server);
                    0
                }
            }
        }
        "migrate" => {
            // Convertit les serveurs `npx mcp-remote URL` en serveurs distants natifs, en
            // reprenant leurs jetons. Sauvegarde de config.json avant toute écriture.
            let dry = !args.iter().any(|a| a == "--apply");
            let only: Vec<&String> = args
                .iter()
                .skip(1)
                .filter(|a| !a.starts_with("--"))
                .collect();
            let path = crate::instance::hub_dir().join("config.json");
            let raw = match std::fs::read_to_string(&path) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("{} : {}", path.display(), e);
                    return 1;
                }
            };
            let mut json: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("config.json illisible : {}", e);
                    return 1;
                }
            };
            let key = if json.get("mcpServers").is_some() {
                "mcpServers"
            } else {
                "servers"
            };
            let Some(servers) = json.get_mut(key).and_then(|v| v.as_object_mut()) else {
                eprintln!("Aucun serveur.");
                return 1;
            };
            let mut changed = 0;
            for (name, entry) in servers.iter_mut() {
                if !only.is_empty() && !only.contains(&name) {
                    continue;
                }
                let Some((url, headers)) = entry
                    .get("args")
                    .and_then(|a| a.as_array())
                    .and_then(|a| mcp_remote_args(a))
                else {
                    continue;
                };
                let has_auth = headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
                let imported = if has_auth {
                    "en-tete Authorization conserve".to_string()
                } else if dry {
                    "jetons mcp-remote a importer".to_string()
                } else {
                    match import_mcp_remote(name, &url) {
                        Ok(true) => "jetons mcp-remote importes au Trousseau".into(),
                        Ok(false) => {
                            "aucun jeton mcp-remote : McpHub oauth login necessaire".into()
                        }
                        Err(e) => {
                            format!("import impossible ({}) : McpHub oauth login necessaire", e)
                        }
                    }
                };
                println!("{:24} {} -> {}", name, url, imported);
                if dry {
                    continue;
                }
                let obj = entry.as_object_mut().expect("objet");
                let backup = Value::Object(obj.clone());
                obj.remove("command");
                obj.remove("args");
                obj.insert("url".into(), Value::String(url));
                if !headers.is_empty() {
                    let h: serde_json::Map<String, Value> = headers
                        .into_iter()
                        .map(|(k, v)| (k, Value::String(v)))
                        .collect();
                    obj.insert("headers".into(), Value::Object(h));
                }
                obj.insert(
                    "auth".into(),
                    Value::String(if has_auth {
                        "none".into()
                    } else {
                        "oauth".into()
                    }),
                );
                obj.insert("_mcpRemote".into(), backup);
                if let Some(env) = obj.get_mut("env").and_then(|e| e.as_object_mut()) {
                    env.remove("PATH");
                }
                changed += 1;
            }
            if dry {
                println!(
                    "\nApercu seulement. Appliquer : McpHub oauth migrate [SERVEUR...] --apply"
                );
                return 0;
            }
            if changed == 0 {
                println!("Rien a migrer.");
                return 0;
            }
            let backup_path = path.with_extension(format!("json.avant-oauth-{}", now_ms() / 1000));
            if let Err(e) = std::fs::write(&backup_path, &raw) {
                eprintln!("Sauvegarde impossible : {}", e);
                return 1;
            }
            crate::vault::restrict_permissions(&backup_path);
            match crate::config::write_raw_atomic(&path, &json) {
                Ok(_) => {
                    println!(
                        "\n{} serveur(s) migre(s). Sauvegarde : {}\nRetour arriere d'un serveur : remettre son bloc _mcpRemote.",
                        changed,
                        backup_path.display()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("Ecriture impossible : {}", e);
                    1
                }
            }
        }
        _ => {
            eprintln!("Usage : McpHub oauth [status | login SERVEUR | login --expired [--dry-run] | logout SERVEUR | migrate [SERVEUR...] [--apply]]");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_login_page_opens_behind_the_window_the_person_works_in() {
        assert_eq!(
            background_open_args("https://example.com/authorize?x=1", None),
            ["-g", "https://example.com/authorize?x=1"]
        );
    }

    #[test]
    fn the_login_page_goes_to_the_browser_instance_the_setting_names() {
        let url = "https://example.com/authorize?x=1";
        let main = LoginBrowser::from_json(&serde_json::json!({ "app": "Brave Browser" })).unwrap();
        assert_eq!(
            background_open_args(url, Some(&main)),
            ["-g", "-n", "-a", "Brave Browser", "--args", url]
        );
        let work = LoginBrowser::from_json(&serde_json::json!({
            "app": "Brave Browser",
            "dataDir": "/Users/a/Browsers/brave/Work"
        }))
        .unwrap();
        assert_eq!(
            background_open_args(url, Some(&work)),
            [
                "-g",
                "-n",
                "-a",
                "Brave Browser",
                "--args",
                "--user-data-dir=/Users/a/Browsers/brave/Work",
                url
            ]
        );
        assert_eq!(work.label(), "Brave Browser (/Users/a/Browsers/brave/Work)");
        let home = LoginBrowser::from_json(
            &serde_json::json!({ "app": "Brave Browser", "dataDir": "~/B" }),
        )
        .unwrap();
        assert_eq!(
            home.data_dir,
            dirs::home_dir().map(|h| h.join("B").to_string_lossy().into_owned())
        );
        assert!(LoginBrowser::from_json(&serde_json::json!({ "app": " " })).is_err());
        assert!(LoginBrowser::from_json(
            &serde_json::json!({ "app": "Brave Browser", "dataDir": 3 })
        )
        .is_err());
        assert_eq!(login_browser_label(None), "le navigateur par defaut");
    }

    #[test]
    fn base64url_et_pkce() {
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
        // Exemple de la RFC 7636, annexe B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn methode_d_authentification_du_client() {
        let mut meta = AuthServerMeta::default();
        assert_eq!(client_auth_method(&meta), "none");
        meta.token_endpoint_auth_methods_supported =
            vec!["client_secret_basic".into(), "client_secret_post".into()];
        assert_eq!(client_auth_method(&meta), "client_secret_basic");
        meta.token_endpoint_auth_methods_supported =
            vec!["client_secret_post".into(), "none".into()];
        assert_eq!(client_auth_method(&meta), "none");
    }

    #[test]
    fn adresse_de_retour_collee() {
        let (state, result) =
            parse_pasted_callback("http://localhost:24680/oauth/callback?code=abc&state=xyz")
                .unwrap();
        assert_eq!(state, "xyz");
        assert_eq!(result, Ok("abc".to_string()));
        let (_, refused) = parse_pasted_callback(
            " http://localhost:24680/oauth/callback?error=access_denied&state=s ",
        )
        .unwrap();
        assert_eq!(refused, Err("access_denied".to_string()));
        assert!(parse_pasted_callback("https://exemple.fr/autre?code=a&state=b").is_err());
        assert!(parse_pasted_callback("http://localhost:24680/oauth/callback?code=a").is_err());
        assert!(parse_pasted_callback("pas une adresse").is_err());
    }

    #[test]
    fn en_tete_www_authenticate() {
        let h = r#"Bearer error="invalid_token", resource_metadata="https://mcp.x.com/.well-known/oauth-protected-resource", scope="a b""#;
        assert_eq!(
            www_param(h, "resource_metadata").as_deref(),
            Some("https://mcp.x.com/.well-known/oauth-protected-resource")
        );
        assert_eq!(www_param(h, "scope").as_deref(), Some("a b"));
        assert_eq!(www_param(h, "nope"), None);
    }

    fn tokens(access: &str, refresh: Option<&str>, expires_in_ms: i64) -> Tokens {
        Tokens {
            access_token: access.into(),
            refresh_token: refresh.map(String::from),
            expires_at: Some((now_ms() as i64 + expires_in_ms) as u64),
            scope: None,
            refresh_refused: None,
        }
    }

    #[test]
    fn un_refus_definitif_du_jeton_se_voit_dans_l_etat() {
        assert!(refusal_is_definitive(
            "jeton refuse (400 Bad Request) : {\"error\":\"invalid_grant\"}"
        ));
        assert!(!refusal_is_definitive(
            "jeton refuse (503 Service Unavailable) : busy"
        ));
        assert!(!refusal_is_definitive(
            "serveur de jetons : connexion refusee"
        ));
        assert!(!refusal_is_definitive(
            "jeton refuse (400 Bad Request) : {\"error\":\"invalid_scope\"}"
        ));
        assert_eq!(
            refusal_reason("jeton refuse (400 Bad Request) : invalid_grant, Invalid refresh token"),
            "invalid_grant"
        );
        let mut refused = tokens("a", Some("r"), -1_000);
        refused.refresh_refused = Some("invalid_grant".into());
        let stored = Stored {
            tokens: Some(refused),
            ..Default::default()
        };
        assert_eq!(
            describe("crm@acme", &stored),
            "connexion a refaire : rafraichissement refuse (invalid_grant), McpHub oauth login crm --tenant acme"
        );
        let mut still_valid = tokens("a", Some("r"), 600_000);
        still_valid.refresh_refused = Some("invalid_grant".into());
        let stored = Stored {
            tokens: Some(still_valid),
            ..Default::default()
        };
        assert!(
            describe("pay", &stored).contains("rafraichissement refuse (a refaire a l'expiration)")
        );
    }

    #[test]
    fn refus_apres_renouvellement_par_un_autre_processus() {
        // Le démon a renouvelé r0 en r1 ; le processus stdio présente encore r0.
        let renewed = tokens("a1", Some("r1"), 3_600_000);
        assert_eq!(
            recovery_after_refusal("r0", Some(&renewed)),
            Recovery::UseStored("a1".into())
        );
        let renewed_but_expired = tokens("a1", Some("r1"), -1);
        assert_eq!(
            recovery_after_refusal("r0", Some(&renewed_but_expired)),
            Recovery::RetryWith("r1".into())
        );
    }

    #[test]
    fn refus_sans_jeton_plus_recent() {
        let same = tokens("a0", Some("r0"), -1);
        assert_eq!(recovery_after_refusal("r0", Some(&same)), Recovery::GiveUp);
        assert_eq!(recovery_after_refusal("r0", None), Recovery::GiveUp);
        assert_eq!(
            recovery_after_refusal("r0", Some(&tokens("a1", None, -1))),
            Recovery::GiveUp
        );
    }

    #[test]
    fn jeton_refuse_deja_remplace() {
        let stored = tokens("a1", Some("r1"), 3_600_000);
        assert!(replaced_since(Some("a0"), &stored));
        assert!(!replaced_since(Some("a1"), &stored));
        assert!(!replaced_since(None, &stored));
        assert!(!replaced_since(Some("a0"), &tokens("a1", Some("r1"), -1)));
    }

    #[test]
    fn verrou_exclusif_entre_ouvertures() {
        let dir = std::env::temp_dir().join(format!("mcphub-oauth-lock-{}", std::process::id()));
        let path = dir.join("x.lock");
        let first = lock_file(&path).expect("premier verrou");
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = path.clone();
        let handle = std::thread::spawn(move || {
            let _second = lock_file(&waiting).expect("second verrou");
            tx.send(()).unwrap();
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(200))
            .is_err());
        drop(first);
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok());
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nom_dans_le_trousseau() {
        assert_eq!(vault_name("tiktok-ads"), "MCPHUB_OAUTH_TIKTOK_ADS");
        assert!(crate::vault::is_valid_name(&vault_name("cloudflare.api")));
    }

    #[test]
    fn urls_sures_et_ressource() {
        assert!(secure_url("https://a.com/x"));
        assert!(secure_url("http://localhost:3000/cb"));
        assert!(!secure_url("http://a.com/x"));
        assert!(!secure_url("file:///Applications/Evil.app"));
        assert!(!secure_url("smb://host/share"));
        assert!(resource_matches(
            "https://mcp.sentry.dev/mcp",
            "https://mcp.sentry.dev/mcp"
        ));
        assert!(resource_matches(
            "https://mcp.sentry.dev",
            "https://mcp.sentry.dev/mcp"
        ));
        assert!(!resource_matches(
            "https://api.github.com",
            "https://mcp.sentry.dev/mcp"
        ));
        assert!(same_target("https://a.com/mcp/", "https://a.com/mcp"));
        assert!(!same_target("https://a.com/mcp", "https://b.com/mcp"));
    }

    #[test]
    fn options_mcp_remote_non_prises_en_charge() {
        let ok = serde_json::json!([
            "-y",
            "mcp-remote@0.15.1",
            "https://x.com/mcp",
            "--header",
            "Authorization: Bearer ${T}"
        ]);
        let (u, h) = mcp_remote_args(ok.as_array().unwrap()).unwrap();
        assert_eq!(u, "https://x.com/mcp");
        assert_eq!(h[0].0, "Authorization");
        let ko = serde_json::json!([
            "-y",
            "mcp-remote",
            "https://x.com/mcp",
            "--transport",
            "sse-only"
        ]);
        assert!(mcp_remote_args(ko.as_array().unwrap()).is_none());
    }

    #[test]
    fn jetons() {
        let v = serde_json::json!({"access_token":"a","expires_in":60,"scope":"x"});
        let t = parse_tokens(&v, Some("r".into())).unwrap();
        assert_eq!(t.refresh_token.as_deref(), Some("r"));
        assert!(t.expires_at.unwrap() > now_ms());
        assert!(parse_tokens(&serde_json::json!({}), None).is_err());
    }
}
