/// Core proxy server: reads JSON-RPC from stdin, routes to child servers.
/// Two modes: discover (2 meta-tools) or passthrough (all tools exposed).
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use tokio::io::{self, AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;

use crate::audit::{AuditConfig, AuditEntry, AuditLogger};
use crate::child::ChildManager;
use crate::config::{Mode, ProxyConfig};
use crate::crawl;
use crate::health::HealthMonitor;
use crate::permissions::{Action, ConfirmStore};
use crate::protocol::*;
use crate::response_cache::ResponseCache;
use crate::search::{IndexedTool, SearchEngine};
use crate::tenant::{CallOrigin, Context, Route};
use crate::untrusted;

mod courly_login;
mod execution;
mod project_gate;

struct AuthorizedTool {
    decision: &'static str,
    policy: String,
    live: ToolDef,
    project_digest: Option<[u8; 32]>,
}
mod script;
mod shared_reads;
use execution::{Presentation, ToolReply};

tokio::task_local! {
    /// Profil du client à l'origine de la requête en cours (ex. /mcp/cursor).
    static REQUEST_PROFILE: Option<String>;
    /// Appel lancé depuis le code mode : nombre de fenêtres de confirmation déjà ouvertes.
    static CODE_RUN: std::sync::Arc<std::sync::atomic::AtomicUsize>;
    /// Tenant de l'appel en cours : noté dans chaque entrée du journal d'audit.
    static CALL_TENANT: Option<String>;
    /// Application à l'origine de l'appel en cours (déclarée par le client McpHub) : notée dans
    /// chaque entrée du journal d'audit.
    static CALL_AGENT: Option<String>;
    /// Client de l'accès distant à l'origine de la requête : noté dans le journal d'audit.
    static REMOTE_CLIENT: Option<String>;
}

/// L'application qui a fait l'appel en cours, si son client McpHub l'a déclarée.
fn call_agent() -> Option<String> {
    CALL_AGENT.try_with(|a| a.clone()).ok().flatten()
}

/// Le dossier de la session d'un appel : son `working_dir`, sinon le dossier du client McpHub.
fn session_root(origin: &CallOrigin) -> Option<std::path::PathBuf> {
    origin.working_dir.clone().or_else(|| origin.cwd.clone())
}

/// Les arguments tels que le cache les distingue : avec le dossier de la session, pour qu'un
/// serveur qui répond selon le projet ne serve jamais à une session le résultat d'une autre.
fn cache_args(arguments: &serde_json::Value) -> serde_json::Value {
    match crate::child::call_root() {
        Some(root) => serde_json::json!({ "arguments": arguments, "root": root.to_string_lossy() }),
        None => arguments.clone(),
    }
}

/// Fenêtres de confirmation au plus par exécution de `mcphub_run`.
const MAX_DIALOGS_PER_RUN: usize = 3;

/// Une fenêtre de confirmation est ouverte : les serveurs capables de piloter l'ordinateur
/// (et donc de cliquer « Autoriser » à la place de l'utilisateur) sont mis en pause.
/// Compteur (et non booléen) : la première fenêtre fermée ne lève pas la pause des autres.
static DIALOG_OPEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Une fenêtre de confirmation ouverte. Le compteur est décrémenté quand la garde disparaît,
/// y compris si l'appel est abandonné en route (délai de `mcphub_run` dépassé) : sinon les
/// serveurs qui pilotent l'ordinateur resteraient en pause pour toujours.
pub(crate) struct DialogOpen;

impl DialogOpen {
    pub(crate) fn enter() -> Self {
        DIALOG_OPEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        DialogOpen
    }
}

impl Drop for DialogOpen {
    fn drop(&mut self) {
        DIALOG_OPEN.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Serveur capable de piloter l'ordinateur : reconnu à son nom, ou déclaré dans sa config
/// (`"controlsComputer": true`, liste `declared`).
pub(crate) fn controls_computer(server: &str, declared: &HashSet<String>) -> bool {
    let s = server.to_ascii_lowercase();
    declared.contains(server)
        || [
            "desktop-commander",
            "computer",
            "applescript",
            "osascript",
            "macos-automator",
            "peekaboo",
            "phonesimulator",
        ]
        .iter()
        .any(|k| s.contains(k))
}

/// Refus récents (empreinte de l'appel) : on ne redemande pas la même chose pendant 5 minutes.
fn recent_denials() -> std::sync::MutexGuard<'static, HashMap<String, Instant>> {
    static D: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Instant>>> =
        std::sync::OnceLock::new();
    D.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Fenêtre de connexion distante (code à recopier) : mêmes pauses que `ask_human`.
pub async fn ask_human_code(
    message: String,
    timeout_secs: u64,
) -> crate::confirm_dialog::CodeAnswer {
    let _open = DialogOpen::enter();
    crate::confirm_dialog::ask_code(message, timeout_secs).await
}

/// Fenêtre de confirmation native ouverte hors d'un appel d'outil (tableau de bord) : les
/// serveurs capables de piloter l'ordinateur sont mis en pause pendant ce temps aussi.
pub async fn ask_human(message: String, timeout_secs: u64) -> crate::confirm_dialog::DialogAnswer {
    ask_human_with(message, timeout_secs, crate::confirm_dialog::CONFIRM_LABELS).await
}

/// Comme `ask_human`, avec un autre titre et d'autres boutons.
pub async fn ask_human_with(
    message: String,
    timeout_secs: u64,
    labels: crate::confirm_dialog::DialogLabels,
) -> crate::confirm_dialog::DialogAnswer {
    let _open = DialogOpen::enter();
    crate::confirm_dialog::ask_with(message, timeout_secs, labels).await
}

/// Owner check of the operating system (Touch ID, else the session password), with the
/// servers able to drive the computer paused meanwhile, like a confirmation window.
pub async fn verify_owner(reason: String, timeout_secs: u64) -> crate::owner_check::OwnerAnswer {
    let _open = DialogOpen::enter();
    tokio::task::spawn_blocking(move || {
        crate::owner_check::verify_blocking(&reason, std::time::Duration::from_secs(timeout_secs))
    })
    .await
    .unwrap_or_else(|e| crate::owner_check::OwnerAnswer::Refused(format!("internal error: {}", e)))
}

/// Appel venu de l'accès distant (Gemini, claude.ai…) : pas de dossier de session, pas de
/// tenant, pas de code mode ni d'outil qui consomme les comptes du propriétaire.
pub fn is_remote_call() -> bool {
    REMOTE_CLIENT.try_with(|c| c.is_some()).unwrap_or(false)
}

pub(crate) fn remote_client_label() -> Option<String> {
    REMOTE_CLIENT.try_with(|c| c.clone()).ok().flatten()
}

/// Outils internes refusés aux clients distants : `mcphub_run` exécute du JavaScript dans
/// un sous-processus, `crawl` consomme le jeton Cloudflare du propriétaire.
const REMOTE_DENIED_TOOLS: &[&str] = &["mcphub_run", "crawl"];

/// Profil actif : celui de la requête HTTP, sinon la variable MCPHUB_PROFILE (mode stdio).
pub fn current_profile() -> Option<String> {
    REQUEST_PROFILE
        .try_with(|p| p.clone())
        .ok()
        .flatten()
        .or_else(|| {
            std::env::var("MCPHUB_PROFILE")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

/// Servers the route guard weighs for one need.
const ROUTE_HINT_SERVERS: usize = 5;

#[derive(Debug, Clone, serde::Serialize, Default)]

pub struct ServerMetrics {
    pub call_count: u64,
    pub error_count: u64,
    pub total_latency_ms: u64,
    pub last_call_time: Option<SystemTime>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GlobalMetrics {
    pub start_time: SystemTime,
    pub total_requests: u64,
    pub active_sse_sessions: usize,
    pub discover_routing: DiscoverRoutingMetrics,
    pub execute_routing: ExecuteRoutingMetrics,
    pub servers: HashMap<String, ServerMetrics>,
    #[serde(skip)]
    pub(crate) feedback: crate::feedback::Feedback,
    /// Per-tool call counts (key = "server__tool"). Used to boost BM25 ranking
    /// so frequently-used tools surface first. Persisted to ~/.McpHub/usage-stats.json.
    pub tool_calls: HashMap<String, u64>,
    /// Par outil ("serveur__outil") : appels réels, erreurs, hits de cache, p50 et p95 sur
    /// les 200 dernières durées. En mémoire seulement (remis à zéro au redémarrage).
    pub tools: HashMap<String, crate::metrics::ToolMetrics>,
}

impl GlobalMetrics {
    /// The JSON-RPC exchange may have succeeded even though the MCP tool failed.
    /// Only actual successes contribute to the routing boost.
    fn record_outcome(
        &mut self,
        process_key: &str,
        tool: &str,
        elapsed: u64,
        error: Option<String>,
        boost: bool,
    ) -> Option<String> {
        self.total_requests += 1;
        let server = self.servers.entry(process_key.to_owned()).or_default();
        server.call_count += 1;
        server.total_latency_ms += elapsed;
        server.last_call_time = Some(SystemTime::now());
        let failed = error.is_some();
        if failed {
            server.error_count += 1;
            server.last_error = error;
        }
        let key = format!("{process_key}__{tool}");
        self.tools
            .entry(key.clone())
            .or_default()
            .record_call(elapsed, failed);
        if boost && !failed {
            if let Some(count) = self.tool_calls.get_mut(&key) {
                *count += 1;
            } else {
                self.tool_calls.insert(key.clone(), 1);
            }
            return Some(key);
        }
        None
    }

    pub fn new() -> Self {
        Self {
            start_time: SystemTime::now(),
            total_requests: 0,
            active_sse_sessions: 0,
            discover_routing: DiscoverRoutingMetrics::default(),
            execute_routing: ExecuteRoutingMetrics::default(),
            servers: HashMap::new(),
            feedback: Default::default(),
            tool_calls: load_usage_stats(),
            tools: HashMap::new(),
        }
    }
}

fn usage_stats_path() -> std::path::PathBuf {
    crate::instance::hub_dir().join("usage-stats.json")
}

fn load_usage_stats() -> HashMap<String, u64> {
    // Les tests ne lisent jamais les statistiques réelles de l'utilisateur.
    if cfg!(test) {
        return HashMap::new();
    }
    let path = usage_stats_path();
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverRouteStrategy {
    IndexedBm25,
    LiveServerLookup,
    ServerListFallback,
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverFilterSource {
    ExplicitServer,
    QueryServerName,
    QueryToolName,
}

#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecuteRouteStrategy {
    ExactCatalogMatch,
    CaseInsensitiveCatalogMatch,
    UncataloguedBypass,
    UnknownToolError,
}

#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct DiscoverRoutingMetrics {
    pub total: u64,
    pub explicit_server: u64,
    pub inferred_server_name: u64,
    pub inferred_tool_name: u64,
    pub indexed_bm25: u64,
    pub live_server_lookup: u64,
    pub server_list_fallback: u64,
}

#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct ExecuteRoutingMetrics {
    pub total: u64,
    pub exact_catalog_match: u64,
    pub case_insensitive_catalog_match: u64,
    pub uncatalogued_bypass: u64,
    pub unknown_tool_error: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscoverRoutingInfo {
    pub strategy: DiscoverRouteStrategy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter_source: Option<DiscoverFilterSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_filter: Option<String>,
    pub reason: String,
}

/// Cooldown after a rate-limit (HTTP 429 / too many requests) error on a server.
const RATE_LIMIT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);
/// Cooldown after a quota/credit exhaustion (HTTP 402 / insufficient credits) error on a server.
const QUOTA_EXHAUSTED_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CooldownKind {
    RateLimit,
    QuotaExhausted,
}

impl CooldownKind {
    fn duration(self) -> std::time::Duration {
        match self {
            Self::RateLimit => RATE_LIMIT_COOLDOWN,
            Self::QuotaExhausted => QUOTA_EXHAUSTED_COOLDOWN,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::RateLimit => "rate-limited",
            Self::QuotaExhausted => "out of credits / quota exceeded",
        }
    }
}

#[derive(Debug, Clone)]
struct ServerCooldown {
    until: Instant,
    kind: CooldownKind,
    reason: String,
}

/// Classifies an upstream error message as quota exhaustion or rate-limiting.
fn classify_cooldown_error(text: &str) -> Option<CooldownKind> {
    let lower = text.to_ascii_lowercase();
    let quota_markers = [
        "insufficient credits",
        "out of credits",
        "no credits remaining",
        "credit balance",
        "credits exhausted",
        "quota exceeded",
        "quota_exceeded",
        "monthly limit",
        "usage limit exceeded",
        "payment required",
        "http 402",
        "status 402",
        "error 402",
        "402 payment",
    ];
    if quota_markers.iter().any(|m| lower.contains(m)) {
        return Some(CooldownKind::QuotaExhausted);
    }
    let rate_markers = [
        "too many requests",
        "rate limit",
        "rate_limit",
        "ratelimit",
        "throttl",
        "http 429",
        "status 429",
        "error 429",
        "429 too many",
    ];
    if rate_markers.iter().any(|m| lower.contains(m)) {
        return Some(CooldownKind::RateLimit);
    }
    None
}

/// Extracts joined text from an MCP tool result when `isError` is `true`.
fn extract_tool_error_text(value: &serde_json::Value) -> Option<String> {
    if value.get("isError").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let parts: Vec<&str> = value
        .get("content")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn short_cooldown_reason(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(text.trim());
    let mut out = String::new();
    for ch in first_line.chars().take(160) {
        out.push(ch);
    }
    if first_line.chars().count() > 160 {
        out.push_str("...");
    }
    out
}

pub struct ProxyServer {
    local_recall: std::sync::OnceLock<crate::recall::Recall>,
    skill_index: Arc<crate::search::DocumentCache>,
    navigation: crate::navigation::Journal,
    projects: Arc<project_gate::ProjectGate>,
    config: Arc<Mutex<ProxyConfig>>,
    child_manager: Arc<ChildManager>,
    search_engine: Arc<Mutex<SearchEngine>>,
    pub metrics: Arc<Mutex<GlobalMetrics>>,
    catalog_refresh_in_progress: Arc<AtomicBool>,
    response_cache: Arc<ResponseCache>,
    shared_reads: Arc<shared_reads::SharedReads>,
    /// Écriture différée de usage-stats.json (au plus une toutes les 2 secondes).
    usage_writer: Arc<crate::metrics::UsageWriter>,
    confirmations: Arc<ConfirmStore>,
    audit: Arc<AuditLogger>,
    /// Requêtes en cours : le redémarrage après une mise à jour attend qu'il n'y en ait plus.
    in_flight: Arc<AtomicUsize>,
    /// Tenants (projects.json) : contexte de chaque appel et instances `serveur@tenant`.
    tenants: Arc<crate::tenant::Registry>,
    /// Dernière relecture des outils d'un serveur après un argument inconnu (par serveur).
    schema_relists: Arc<std::sync::Mutex<HashMap<String, Instant>>>,
    /// Serveurs mis en pause brièvement après un refus de quota ou de limite de débit.
    server_cooldowns: Arc<std::sync::Mutex<HashMap<String, ServerCooldown>>>,
}

struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Résultat du contrôle de permission avant un appel d'outil.
/// L'appel soumis au contrôle des permissions : mode d'appel, serveur, outil et arguments.
struct GateTarget<'a> {
    mode: &'static str,
    server: &'a str,
    /// Processus visé : `serveur@tenant` pour un tenant. Porte la confirmation humaine, qui
    /// ne vaut donc jamais pour l'autre périmètre.
    instance: &'a str,
    tool: &'a str,
    arguments: &'a serde_json::Value,
}

enum PolicyGate {
    /// L'appel peut partir. `decision` = "allow" ou "confirmed", `policy` = source de la règle.
    Proceed {
        decision: &'static str,
        policy: String,
    },
    /// Réponse déjà prête (blocage ou demande de confirmation), à renvoyer telle quelle.
    Respond(JsonRpcResponse),
}

impl ProxyServer {
    pub fn new(config: ProxyConfig) -> Self {
        crate::toolguard::configure(config.guard.clone());
        let mut search_engine = SearchEngine::new();
        search_engine.set_aliases(crate::routing::search_aliases(&config.routing));
        search_engine.set_intents(crate::routing::search_intents(&config.routing));
        let response_cache = ResponseCache::new();
        response_cache.set_ttl_secs(config.response_cache.ttl_secs);
        let child_manager = Arc::new(ChildManager::new(
            config.servers.clone(),
            config.idle_timeout_ms,
            config.request_timeout_secs,
        ));
        child_manager.set_exclusive(config.controls_computer.clone());

        Self {
            local_recall: Default::default(),
            navigation: Default::default(),
            projects: Arc::new(project_gate::ProjectGate::local()),
            config: Arc::new(Mutex::new(config)),
            child_manager,
            search_engine: Arc::new(Mutex::new(search_engine)),
            metrics: Arc::new(Mutex::new(GlobalMetrics::new())),
            catalog_refresh_in_progress: Arc::new(AtomicBool::new(false)),
            response_cache: Arc::new(response_cache),
            skill_index: Arc::default(),
            shared_reads: Arc::default(),
            usage_writer: Arc::new(crate::metrics::UsageWriter::new(
                usage_stats_path(),
                crate::metrics::USAGE_WRITE_INTERVAL,
            )),
            confirmations: Arc::new(ConfirmStore::new()),
            audit: Arc::new(AuditLogger::new(crate::audit::default_path())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            tenants: Arc::new(crate::tenant::Registry::new(crate::tenant::projects_path())),
            schema_relists: Arc::new(std::sync::Mutex::new(HashMap::new())),
            server_cooldowns: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    fn active_cooldown(&self, process_key: &str) -> Option<(u64, CooldownKind, String)> {
        let now = Instant::now();
        let mut map = self
            .server_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match map.get(process_key) {
            Some(entry) if entry.until > now => {
                let remaining = (entry.until - now).as_secs().max(1);
                Some((remaining, entry.kind, entry.reason.clone()))
            }
            Some(_) => {
                map.remove(process_key);
                None
            }
            None => None,
        }
    }

    /// Erreur `macos_permission_missing:` : McpHub lance la commande `permissionRequest` de la
    /// config de ce serveur (jamais rien tiré du message) et rend une note pour l'agent.
    async fn permission_note(&self, process_key: &str, error_text: &str) -> Option<String> {
        if !error_text
            .trim_start()
            .starts_with(crate::permission_request::ERROR_CODE)
        {
            return None;
        }
        let config = self.child_manager.permission_request(process_key).await;
        crate::permission_request::handle(process_key, error_text, config.as_ref()).await
    }

    fn record_cooldown(&self, process_key: &str, kind: CooldownKind, reason: &str) {
        let mut map = self
            .server_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(
            process_key.to_string(),
            ServerCooldown {
                until: Instant::now() + kind.duration(),
                kind,
                reason: short_cooldown_reason(reason),
            },
        );
    }

    fn clear_cooldown(&self, process_key: &str) {
        let mut map = self
            .server_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(process_key);
    }

    /// Finds an enabled, visible, non-cooled-down alternative server/tool for the same task
    /// when `failing_server/tool` hits a quota or rate-limit error.
    async fn find_alternative_server(
        &self,
        failing_server: &str,
        tool: &str,
        ctx: &Context,
    ) -> Option<(String, String)> {
        let open = self.tenants.open_servers();
        let profile = current_profile();
        let now = Instant::now();
        let cooled: HashSet<String> = {
            let map = self
                .server_cooldowns
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|(_, entry)| entry.until > now)
                .map(|(k, _)| k.split('@').next().unwrap_or(k).to_ascii_lowercase())
                .collect()
        };
        let (intent, allowed_servers) = {
            let cfg = self.config.lock().await;
            let intent = cfg
                .routing
                .get(failing_server)
                .and_then(|r| r.intent.clone())
                .unwrap_or_default();
            let failing_lower = failing_server.to_ascii_lowercase();
            let allowed: HashSet<String> = cfg
                .servers
                .keys()
                .filter(|&name| {
                    let lower = name.to_ascii_lowercase();
                    lower != failing_lower
                        && !cooled.contains(&lower)
                        && crate::tenant::route(ctx, name, &open).is_ok()
                        && crate::toolguard::server_visible(name, profile.as_deref())
                })
                .cloned()
                .collect();
            (intent, allowed)
        };
        if allowed_servers.is_empty() {
            return None;
        }
        let usage = self.metrics.lock().await.tool_calls.clone();
        let engine = self.search_engine.lock().await;
        let tool_desc = engine
            .find_tool_case_insensitive(failing_server, tool)
            .map(|t| t.tool_def.description.clone())
            .unwrap_or_default();
        // Strip the failing server's own prefix from the tool name so BM25 doesn't bias toward it.
        let clean_tool = tool.replace(['_', '-'], " ").replace(failing_server, " ");
        let query = format!("{} {} {}", clean_tool, intent, tool_desc);
        let ranked = engine.literal_alternatives(&query, &allowed_servers, &usage);
        for (score, candidate) in ranked {
            if score <= 0.0 {
                break;
            }
            if crate::toolguard::block_reason(
                &candidate.server_name,
                &candidate.original_name,
                Some(&candidate.tool_def),
                profile.as_deref(),
            )
            .is_none()
            {
                return Some((
                    candidate.server_name.clone(),
                    candidate.original_name.clone(),
                ));
            }
        }
        None
    }

    /// Contexte d'un appel (McpHub ou tenant), déduit par le démon du dossier transmis.
    fn call_context(&self, origin: &CallOrigin) -> Result<Context, String> {
        self.tenants.context(origin)
    }

    /// Route d'un appel vers un serveur (nom canonique) ; prépare l'instance du tenant.
    /// Seul chemin vers une instance `serveur@tenant`.
    async fn route_call(&self, ctx: &Context, server: &str) -> Result<Route, String> {
        let route = crate::tenant::route(ctx, server, &self.tenants.open_servers())?;
        if let (
            Route::Tenant {
                server, instance, ..
            },
            Context::Tenant(def),
        ) = (&route, ctx)
        {
            self.ensure_instance(def.clone(), server, instance).await?;
        }
        Ok(route)
    }

    async fn ensure_instance(
        &self,
        def: Arc<crate::tenant::TenantDef>,
        server: &str,
        instance: &str,
    ) -> Result<(), String> {
        let present = self.child_manager.has_config(instance).await;
        if !self.tenants.needs_derivation(instance, present) {
            return Ok(());
        }
        let base = server.to_string();
        // Lectures du Trousseau : bloquantes, hors du fil asynchrone.
        let derived =
            tokio::task::spawn_blocking(move || crate::tenant::derive_from_vault(&def, &base))
                .await
                .map_err(|e| format!("instance {} : {}", instance, e))
                .and_then(|r| r);
        let config = match derived {
            Ok(config) => config,
            Err(e) => {
                // Secret retiré ou config devenue invalide : l'instance lancée avec les anciens
                // secrets ne doit pas continuer à servir.
                self.child_manager.remove_instance(instance).await;
                return Err(e);
            }
        };
        self.child_manager
            .set_instance_config(instance, config)
            .await;
        self.tenants.mark_derived(instance);
        Ok(())
    }

    async fn refuse_for_tenant(
        &self,
        id: Option<serde_json::Value>,
        ctx: Option<&Context>,
        server: &str,
        tool: &str,
        reason: String,
    ) -> JsonRpcResponse {
        self.record_audit(AuditEntry {
            server: server.to_string(),
            tool: tool.to_string(),
            mode: "discover",
            decision: "deny",
            status: "blocked",
            policy: "tenant".into(),
            tenant: ctx.and_then(|c| c.tenant_id()).map(String::from),
            ..Default::default()
        })
        .await;
        JsonRpcResponse::error_with_data(
            id,
            -32001,
            format!("Bloque par McpHub (tenants) : {}", reason),
            serde_json::json!({
                "server": server,
                "tool": tool,
                "policy": "tenant",
                "hint": "Cloisonnement des comptes clients : ne pas contourner, verifier working_dir ou le signaler a l'utilisateur."
            }),
        )
    }

    /// Process groups of the running local servers, for the resource counter.
    pub async fn server_process_groups(&self) -> Vec<(String, Vec<u32>)> {
        self.child_manager.process_groups().await
    }

    pub async fn recheck_authorized_server(&self, server: &str) -> bool {
        self.child_manager.clear_start_failure(server).await;
        self.index_now(server).await.is_ok()
    }

    /// Instance de tenant en cours d'exécution (tableau de bord).
    pub async fn instance_running(&self, instance: &str) -> bool {
        self.child_manager.is_running(instance).await
    }

    /// Arrête les instances du tenant et oublie leurs configs : le prochain appel relit son
    /// coffre et projects.json (après un secret écrit, des serveurs modifiés ou un retrait).
    pub async fn reset_tenant(&self, tenant: &str) {
        self.tenants.forget_tenant(tenant);
        self.child_manager.remove_tenant_instances(tenant).await;
    }

    /// Action faite depuis le tableau de bord, notée au journal d'audit (jamais de valeur).
    pub async fn record_dashboard_audit(&self, entry: AuditEntry) {
        self.record_audit(entry).await;
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    async fn audit_config(&self) -> AuditConfig {
        self.config.lock().await.audit.clone()
    }

    async fn record_audit(&self, mut entry: AuditEntry) {
        if entry.tenant.is_none() {
            entry.tenant = CALL_TENANT.try_with(|t| t.clone()).ok().flatten();
        }
        if entry.agent.is_none() {
            entry.agent = call_agent();
        }
        if entry.remote_client.is_none() {
            entry.remote_client = REMOTE_CLIENT.try_with(|c| c.clone()).ok().flatten();
        }
        let cfg = self.audit_config().await;
        self.audit.record(&cfg, entry);
    }

    async fn check_project_access(
        &self,
        id: &Option<serde_json::Value>,
        mode: &'static str,
        server: &str,
        tool: &str,
        arguments: &serde_json::Value,
    ) -> Result<Option<[u8; 32]>, Box<JsonRpcResponse>> {
        let checked_project = self.projects.check(
            server,
            tool,
            arguments,
            crate::child::call_root().as_deref(),
        );
        match checked_project {
            Ok(digest) => Ok(digest),
            Err(reason) => {
                self.record_audit(AuditEntry {
                    server: server.to_owned(),
                    tool: tool.to_owned(),
                    mode,
                    decision: "deny",
                    status: "blocked",
                    policy: "project".into(),
                    ..Default::default()
                })
                .await;
                let message = if is_remote_call() {
                    "Refused by local project policy".to_string()
                } else {
                    reason
                };
                Err(Box::new(JsonRpcResponse::error_with_data(
                    id.clone(),
                    -32001,
                    message,
                    serde_json::json!({"policy": "project"}),
                )))
            }
        }
    }

    /// Applique les permissions (allow / confirm / deny) avant tout appel d'outil,
    /// y compris quand la réponse viendrait du cache.
    async fn policy_gate(
        &self,
        id: &Option<serde_json::Value>,
        mode: &'static str,
        route: &Route,
        tool: &str,
        arguments: &serde_json::Value,
        confirmation_token: Option<&str>,
    ) -> Result<AuthorizedTool, Box<JsonRpcResponse>> {
        // Permissions et épinglage portent sur le serveur de base ; le processus démarré est
        // l'instance du tenant le cas échéant.
        let server = route.server();
        let project_digest = self
            .check_project_access(id, mode, server, tool, arguments)
            .await?;
        let permissions = self.config.lock().await.permissions.clone();
        // Toujours partir de la définition EN DIRECT : le serveur est démarré (ou réveillé)
        // avant le contrôle, donc épinglé et analysé avant que l'appel parte.
        let checked = match self.child_manager.live_tool(route.key(), tool).await {
            Ok(Some(def)) => match crate::toolguard::block_reason(
                server,
                tool,
                Some(&def),
                current_profile().as_deref(),
            ) {
                Some(reason) => Err(reason),
                None => Ok(def),
            },
            Ok(None) => Err(format!(
                "outil '{}' non annonce par le serveur (verifier le nom avec mcphub_search)",
                tool
            )),
            Err(e) => Err(format!("serveur indisponible : {}", e)),
        };
        let tool_def = match checked {
            Ok(def) => def,
            Err(reason) => {
                self.record_audit(AuditEntry {
                    server: server.to_string(),
                    tool: tool.to_string(),
                    mode,
                    decision: "deny",
                    status: "blocked",
                    policy: "toolguard".into(),
                    arguments: Some(arguments.clone()),
                    ..Default::default()
                })
                .await;
                return Err(Box::new(JsonRpcResponse::error_with_data(
                    id.clone(),
                    -32001,
                    format!("Bloque par McpHub : {}/{} : {}", server, tool, reason),
                    serde_json::json!({
                        "server": server,
                        "tool": tool,
                        "policy": "toolguard",
                        "hint": "Ne pas reessayer ni chercher a contourner : le signaler a l'utilisateur."
                    }),
                )));
            }
        };
        let decision = permissions.decide_with(server, tool, tool_def.declared_destructive());
        if matches!(decision.action, Action::Confirm) {
            script::barrier().await;
        }
        let target = GateTarget {
            mode,
            server,
            instance: route.key(),
            tool,
            arguments,
        };
        match self
            .permission_gate(id, target, confirmation_token, &permissions, decision)
            .await
        {
            PolicyGate::Proceed { decision, policy } => Ok(AuthorizedTool {
                decision,
                policy,
                live: tool_def,
                project_digest,
            }),
            PolicyGate::Respond(response) => Err(Box::new(response)),
        }
    }

    /// Outils internes qui installent et lancent un programme (`server: "mcphub"`) : une règle
    /// explicite l'emporte, sinon confirmation humaine, quel que soit `default`.
    async fn hub_tool_gate(
        &self,
        id: &Option<serde_json::Value>,
        tool: &str,
        arguments: &serde_json::Value,
        confirmation_token: Option<&str>,
    ) -> PolicyGate {
        let default = crate::permissions::Decision {
            action: Action::Confirm,
            source: "mcphub:install".into(),
            reason: Some("installe et lance un nouveau serveur MCP sur cette machine".into()),
        };
        self.hub_gate_with(id, "library", tool, arguments, confirmation_token, default)
            .await
    }

    /// Contrôle d'un outil interne : une règle explicite `server: "mcphub"` l'emporte, sinon
    /// la décision par défaut de l'outil.
    async fn hub_gate_with(
        &self,
        id: &Option<serde_json::Value>,
        mode: &'static str,
        tool: &str,
        arguments: &serde_json::Value,
        confirmation_token: Option<&str>,
        default: crate::permissions::Decision,
    ) -> PolicyGate {
        let permissions = self.config.lock().await.permissions.clone();
        let decision = permissions.rule_for("mcphub", tool).unwrap_or(default);
        let target = GateTarget {
            mode,
            server: "mcphub",
            instance: "mcphub",
            tool,
            arguments,
        };
        self.permission_gate(id, target, confirmation_token, &permissions, decision)
            .await
    }

    async fn permission_gate(
        &self,
        id: &Option<serde_json::Value>,
        target: GateTarget<'_>,
        confirmation_token: Option<&str>,
        permissions: &crate::permissions::PermissionsConfig,
        decision: crate::permissions::Decision,
    ) -> PolicyGate {
        let GateTarget {
            mode,
            server,
            instance,
            tool,
            arguments,
        } = target;
        if DIALOG_OPEN.load(std::sync::atomic::Ordering::SeqCst) > 0
            && controls_computer(server, &self.config.lock().await.controls_computer)
        {
            return PolicyGate::Respond(JsonRpcResponse::error(
                id.clone(),
                -32001,
                format!(
                    "{} : en pause pendant qu'une confirmation McpHub attend l'utilisateur. Reessayer apres sa reponse.",
                    server
                ),
            ));
        }
        let base_entry = || AuditEntry {
            server: server.to_string(),
            tool: tool.to_string(),
            mode,
            policy: decision.source.clone(),
            arguments: Some(arguments.clone()),
            ..Default::default()
        };
        match decision.action {
            Action::Allow => PolicyGate::Proceed {
                decision: "allow",
                policy: decision.source.clone(),
            },
            Action::Deny => {
                self.record_audit(AuditEntry {
                    decision: "deny",
                    status: "blocked",
                    ..base_entry()
                })
                .await;
                let reason = decision
                    .reason
                    .clone()
                    .map(|r| format!(" Raison : {}.", r))
                    .unwrap_or_default();
                PolicyGate::Respond(JsonRpcResponse::error_with_data(
                    id.clone(),
                    -32001,
                    format!(
                        "Bloque par la politique McpHub ({}) : {}/{} est interdit.{}",
                        decision.source, server, tool, reason
                    ),
                    serde_json::json!({
                        "server": server,
                        "tool": tool,
                        "policy": decision.source,
                        "hint": "Cet appel est interdit par ~/.McpHub/config.json (settings.permissions). Ne pas reessayer : le signaler a l'utilisateur."
                    }),
                ))
            }
            Action::Confirm => {
                let fp = crate::permissions::fingerprint(instance, tool, arguments);
                // Confirmation humaine d'abord : fenêtre macOS que l'agent ne peut pas valider.
                if permissions.confirm_via_dialog && confirmation_token.is_none() {
                    let policy_src = decision.source.clone();
                    let deny = |msg: String, decision_label: &'static str| {
                        let entry = AuditEntry {
                            decision: decision_label,
                            status: "blocked",
                            ..base_entry()
                        };
                        let policy_src = policy_src.clone();
                        let rid = id.clone();
                        async move {
                            self.record_audit(entry).await;
                            PolicyGate::Respond(JsonRpcResponse::error_with_data(
                                rid,
                                -32001,
                                msg,
                                serde_json::json!({
                                    "server": server,
                                    "tool": tool,
                                    "policy": policy_src,
                                    "hint": "Ne pas reessayer automatiquement : demander a l'utilisateur ce qu'il souhaite."
                                }),
                            ))
                        }
                    };
                    // Même demande refusée il y a moins de 5 minutes : pas de harcèlement.
                    let recently_denied = {
                        let mut d = recent_denials();
                        d.retain(|_, t| t.elapsed() < std::time::Duration::from_secs(300));
                        d.contains_key(&fp)
                    };
                    if recently_denied {
                        return deny(
                            format!(
                                "{}/{} : refuse par l'utilisateur il y a moins de 5 minutes.",
                                server, tool
                            ),
                            "human_denied",
                        )
                        .await;
                    }
                    let in_code = CODE_RUN.try_with(|c| c.clone()).ok();
                    if let Some(counter) = &in_code {
                        if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                            >= MAX_DIALOGS_PER_RUN
                        {
                            return deny(
                                format!("Code mode : plus de {} confirmations dans une meme execution, refuse.", MAX_DIALOGS_PER_RUN),
                                "deny",
                            )
                            .await;
                        }
                    }
                    let reason = decision
                        .reason
                        .clone()
                        .unwrap_or_else(|| "action sensible".into());
                    let mut origin = match current_profile() {
                        Some(p) => format!("mode {}, profil {}", mode, p),
                        None => format!("mode {}", mode),
                    };
                    if in_code.is_some() {
                        origin.push_str(", code mode (mcphub_run)");
                    }
                    let preview = crate::audit::safe_arguments(arguments);
                    let message = crate::confirm_dialog::build_message(
                        instance, tool, &reason, &preview, arguments, &origin,
                    );
                    let answer = {
                        let _open = DialogOpen::enter();
                        crate::confirm_dialog::ask(message, permissions.dialog_timeout_secs).await
                    };
                    match answer {
                        crate::confirm_dialog::DialogAnswer::Allow => {
                            return PolicyGate::Proceed {
                                decision: "confirmed_human",
                                policy: decision.source.clone(),
                            };
                        }
                        crate::confirm_dialog::DialogAnswer::Deny => {
                            recent_denials().insert(fp.clone(), Instant::now());
                            return deny(
                                format!("L'utilisateur a refuse {}/{} dans la fenetre de confirmation McpHub.", server, tool),
                                "human_denied",
                            )
                            .await;
                        }
                        crate::confirm_dialog::DialogAnswer::Timeout => {
                            return deny(
                                format!("Pas de reponse de l'utilisateur dans la fenetre de confirmation McpHub : {}/{} non execute.", server, tool),
                                "human_timeout",
                            )
                            .await;
                        }
                        crate::confirm_dialog::DialogAnswer::Unavailable => {
                            if !permissions.dialog_fallback_token {
                                return deny(
                                    format!("{}/{} demande une confirmation, mais aucune fenetre ne peut s'afficher (session sans ecran). Refuse.", server, tool),
                                    "deny",
                                )
                                .await;
                            }
                            // confirmVia "auto" : repli sur le jeton ci-dessous.
                        }
                    }
                } else if permissions.confirm_via_dialog
                    && !permissions.dialog_fallback_token
                    && confirmation_token.is_some()
                {
                    // Mode fenêtre seule : aucun jeton n'est jamais émis, donc aucun n'est valable.
                    self.record_audit(AuditEntry {
                        decision: "invalid_token",
                        status: "blocked",
                        ..base_entry()
                    })
                    .await;
                    return PolicyGate::Respond(JsonRpcResponse::error(
                        id.clone(),
                        -32001,
                        "Confirmation par jeton desactivee : rappeler sans jeton, une fenetre s'ouvrira pour l'utilisateur.".into(),
                    ));
                }
                match confirmation_token {
                    Some(token) if self.confirmations.consume(token, &fp) => PolicyGate::Proceed {
                        decision: "confirmed",
                        policy: decision.source.clone(),
                    },
                    Some(_) => {
                        self.record_audit(AuditEntry {
                            decision: "invalid_token",
                            status: "blocked",
                            ..base_entry()
                        })
                        .await;
                        PolicyGate::Respond(JsonRpcResponse::error(
                            id.clone(),
                            -32001,
                            "Jeton de confirmation invalide, expire, deja utilise, ou arguments differents de ceux confirmes. Refaire l'appel sans jeton pour en obtenir un nouveau, et redemander l'accord de l'utilisateur.".into(),
                        ))
                    }
                    None => {
                        let Some(token) =
                            self.confirmations.issue(&fp, permissions.confirm_ttl_secs)
                        else {
                            self.record_audit(AuditEntry {
                                decision: "deny",
                                status: "blocked",
                                ..base_entry()
                            })
                            .await;
                            return PolicyGate::Respond(JsonRpcResponse::error(
                                id.clone(),
                                -32001,
                                "Confirmation impossible : aucune source d'alea du systeme (/dev/urandom illisible). Rien n'a ete execute.".into(),
                            ));
                        };
                        self.record_audit(AuditEntry {
                            decision: "confirm_requested",
                            status: "pending",
                            ..base_entry()
                        })
                        .await;
                        let preview = crate::audit::safe_arguments(arguments);
                        let reason = decision
                            .reason
                            .clone()
                            .unwrap_or_else(|| "action sensible".into());
                        let text = format!(
                            "CONFIRMATION REQUISE par McpHub ({}, {}).\n\
                             Appel : serveur `{}`, outil `{}`\n\
                             Arguments : {}\n\n\
                             Montre cet appel a l'utilisateur et demande-lui un accord explicite. \
                             Seulement s'il accepte, rappelle le meme outil avec exactement les memes \
                             serveur, outil et arguments, plus {}: \"{}\". \
                             Le jeton est valable {} secondes et une seule fois. Ne confirme jamais a sa place.",
                            decision.source,
                            reason,
                            instance,
                            tool,
                            preview,
                            if mode == "passthrough" {
                                "l'argument `_mcphub_confirmation_token` (dans les arguments de l'outil)"
                            } else {
                                "le parametre `confirmation_token` de mcphub_call"
                            },
                            token,
                            permissions.confirm_ttl_secs
                        );
                        // `_meta` est conservé par tous les clients MCP ; `_mcphub` reste pour
                        // les intégrations existantes (code mode).
                        let pending = serde_json::json!({
                            "status": "confirmation_required",
                            "confirmation_token": token,
                            "expires_in_secs": permissions.confirm_ttl_secs,
                            "server": server,
                            "tool": tool,
                            "policy": decision.source,
                        });
                        PolicyGate::Respond(JsonRpcResponse::success(
                            id.clone(),
                            serde_json::json!({
                                "content": [{ "type": "text", "text": text }],
                                "isError": false,
                                "_meta": { "mcphub": pending.clone() },
                                "_mcphub": pending,
                            }),
                        ))
                    }
                }
            }
        }
    }

    /// Initialize proxy: load cache, start background tasks.
    /// Call this before stdio_loop() or serving SSE.
    pub async fn init(&self) {
        let configured_server_names = self.configured_server_names().await;
        let configured_server_hashes = {
            let config = self.config.lock().await;
            crate::cache::server_config_hashes(&config.servers)
        };
        let mut catalog_refresh_reason = None;
        let mut refresh_server_names: Vec<String> = Vec::new();
        let removed_server_names: Vec<String> = Vec::new();

        // 1. Load cache synchronously FIRST (instant, <1ms)
        if let Some(cached) = crate::cache::load_cache() {
            let all_tools = indexed_tools_from_servers(&cached.servers);
            if !all_tools.is_empty() {
                let mut eng = self.search_engine.lock().await;
                eng.build_index(all_tools);
                eprintln!(
                    "[McpHub][INFO] Ready: {} tools from cache",
                    eng.tool_count()
                );
            } else {
                catalog_refresh_reason = Some("cache is empty".to_string());
                refresh_server_names = configured_server_names.clone();
            }

            if cached.version != env!("CARGO_PKG_VERSION") {
                catalog_refresh_reason = Some(format!(
                    "cache version {} differs from binary {}",
                    cached.version,
                    env!("CARGO_PKG_VERSION")
                ));
                refresh_server_names = configured_server_names.clone();
            }

            let cached_server_names: HashSet<String> = cached
                .servers
                .keys()
                .chain(cached.errors.keys())
                .cloned()
                .collect();
            let missing_servers: Vec<String> = configured_server_names
                .iter()
                .filter(|name| !cached_server_names.contains(*name))
                .cloned()
                .collect();
            let stale_servers: Vec<String> = configured_server_names
                .iter()
                .filter(|name| {
                    cached.server_hashes.get(*name) != configured_server_hashes.get(*name)
                        || cached.errors.contains_key(*name)
                })
                .cloned()
                .collect();
            let mut refresh_candidates = stale_servers;
            for missing_server in missing_servers {
                if !refresh_candidates.contains(&missing_server) {
                    refresh_candidates.push(missing_server);
                }
            }
            if !refresh_candidates.is_empty() && catalog_refresh_reason.is_none() {
                catalog_refresh_reason = Some(format!(
                    "cache needs refresh for {} configured server(s): {}",
                    refresh_candidates.len(),
                    refresh_candidates.join(", ")
                ));
                refresh_server_names = refresh_candidates;
            }
        } else {
            eprintln!("[McpHub][WARN] No cache found. Run 'McpHub generate' for instant startup.");
            catalog_refresh_reason = Some("cache not found".to_string());
            refresh_server_names = configured_server_names.clone();
        }

        // 2. Start idle reaper
        let manager_reap = self.child_manager.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
                crate::jobs::reap();
                manager_reap.reap_idle().await;
            }
        });

        // 3. Start config & cache hot-reload watcher
        let engine_watch = self.search_engine.clone();
        let config_watch = self.config.clone();
        let child_manager_watch = self.child_manager.clone();
        let refresh_watch = self.catalog_refresh_in_progress.clone();
        tokio::spawn(async move {
            config_and_cache_watcher(
                engine_watch,
                config_watch,
                child_manager_watch,
                refresh_watch,
            )
            .await;
        });

        // 4. Start health monitor (notifications + auto-restart)
        let config = self.config.lock().await;
        if config.health_notifications {
            let monitor = HealthMonitor::new(
                self.child_manager.clone(),
                config.health_check_interval_secs,
                config.health_auto_restart,
            );
            tokio::spawn(async move {
                monitor.run().await;
            });
        }

        let preload_delay_ms = config.preload_delay_ms;
        let keep_preloaded_warm = config.keep_preloaded_warm;
        drop(config);

        // Outils changés en cours de route (`notifications/tools/list_changed`) : relus,
        // contrôlés et réindexés.
        tokio::spawn(watch_tools_changed(
            crate::child::subscribe_tools_changed(),
            self.child_manager.clone(),
            self.search_engine.clone(),
        ));

        // 5. Préchauffage en tâche de fond : ni le démarrage ni l'écoute HTTP ne l'attendent.
        let preload_names = self.preload_targets().await;
        // Préchauffer pour arrêter trente minutes plus tard ne sert qu'au premier appel : ces
        // serveurs restent en vie, sauf réglage contraire.
        if keep_preloaded_warm {
            self.child_manager
                .set_keep_warm(preload_names.iter().cloned());
        }
        if !preload_names.is_empty() {
            tokio::spawn(preload_servers(
                self.child_manager.clone(),
                preload_names,
                preload_delay_ms,
            ));
        }

        if let Some(reason) = catalog_refresh_reason {
            spawn_catalog_refresh(
                reason,
                self.child_manager.clone(),
                self.search_engine.clone(),
                CatalogChanges {
                    names_to_refresh: refresh_server_names,
                    removed_names: removed_server_names,
                    server_hashes: configured_server_hashes,
                },
                preload_delay_ms,
                self.catalog_refresh_in_progress.clone(),
            );
        }
    }

    /// Serveurs à préchauffer d'après `settings.preload`. Un nom inconnu (ou désactivé, donc
    /// absent de la config) et un serveur interdit par les permissions sont écartés et journalisés.
    async fn preload_targets(&self) -> Vec<String> {
        let (preload, auto_count, permissions, mut configured) = {
            let config = self.config.lock().await;
            (
                config.preload.clone(),
                config.preload_auto_count,
                config.permissions.clone(),
                config.servers.keys().cloned().collect::<Vec<String>>(),
            )
        };
        configured.sort();

        let allowed = |name: &String| {
            let denied = permissions.denies_server(name);
            if denied {
                eprintln!(
                    "[McpHub][INFO] Prechauffage : {} interdit par les permissions, ignore",
                    name
                );
            }
            !denied
        };

        match preload {
            crate::config::Preload::None => Vec::new(),
            crate::config::Preload::All => configured.into_iter().filter(allowed).collect(),
            crate::config::Preload::Auto => {
                // Les interdits sont écartés avant le classement : ils ne prennent pas de place.
                let eligible: Vec<String> = configured
                    .into_iter()
                    .filter(|name| !permissions.denies_server(name))
                    .collect();
                let metrics = self.metrics.lock().await;
                most_called_servers(&metrics.tool_calls, &eligible, auto_count)
            }
            crate::config::Preload::Some(names) => {
                let mut resolved = Vec::new();
                for name in names {
                    match self.child_manager.resolve_name(&name).await {
                        Some(key) if !resolved.contains(&key) => resolved.push(key),
                        Some(_) => {}
                        None => eprintln!(
                            "[McpHub][WARN] Prechauffage : serveur inconnu ou desactive, ignore : {}",
                            name
                        ),
                    }
                }
                resolved.into_iter().filter(allowed).collect()
            }
        }
    }

    pub async fn shutdown(&self) {
        // Les compteurs d'usage en attente d'écriture différée ne sont pas perdus à l'arrêt.
        self.usage_writer.flush();
        self.child_manager.stop_all().await;
    }

    /// Minimal init for stdio mode: load cache, no HTTP server, no preload, no health monitor,
    /// no idle reaper. Goal: respond to initialize + tools/list as fast and quietly as possible.
    /// Seule tâche de fond : sans cache, ou pour les serveurs configurés que le cache ne connaît
    /// pas, le catalogue est construit une fois (sinon la recherche ne trouverait jamais rien).
    pub async fn init_minimal(&self) {
        if let Some(recall) = crate::recall::Recall::local(&crate::instance::hub_dir()) {
            let _ = self.local_recall.set(recall);
        }
        let configured = self.configured_server_names().await;
        let cached = crate::cache::load_cache();
        if let Some(cached) = &cached {
            let all_tools = indexed_tools_from_servers(&cached.servers);
            if !all_tools.is_empty() {
                let mut eng = self.search_engine.lock().await;
                eng.build_index(all_tools);
            }
        }
        let to_build = servers_missing_from_cache(&configured, cached.as_ref());
        if to_build.is_empty() {
            return;
        }
        let (server_hashes, delay_ms) = {
            let config = self.config.lock().await;
            (
                crate::cache::server_config_hashes(&config.servers),
                config.preload_delay_ms,
            )
        };
        spawn_catalog_refresh(
            format!("stdio: {} server(s) not in cache", to_build.len()),
            self.child_manager.clone(),
            self.search_engine.clone(),
            CatalogChanges {
                names_to_refresh: to_build,
                removed_names: Vec::new(),
                server_hashes,
            },
            delay_ms,
            self.catalog_refresh_in_progress.clone(),
        );
    }

    async fn normalize_result_for_profile(&self, result: serde_json::Value) -> serde_json::Value {
        let media_profile = {
            let config = self.config.lock().await;
            config.media_profile.clone()
        };
        normalize_child_result(result, &media_profile)
    }

    async fn record_discover_route(
        &self,
        strategy: DiscoverRouteStrategy,
        filter_source: Option<DiscoverFilterSource>,
    ) {
        let mut metrics = self.metrics.lock().await;
        metrics.discover_routing.total += 1;

        if let Some(filter_source) = filter_source {
            match filter_source {
                DiscoverFilterSource::ExplicitServer => {
                    metrics.discover_routing.explicit_server += 1;
                }
                DiscoverFilterSource::QueryServerName => {
                    metrics.discover_routing.inferred_server_name += 1;
                }
                DiscoverFilterSource::QueryToolName => {
                    metrics.discover_routing.inferred_tool_name += 1;
                }
            }
        }

        match strategy {
            DiscoverRouteStrategy::IndexedBm25 => metrics.discover_routing.indexed_bm25 += 1,
            DiscoverRouteStrategy::LiveServerLookup => {
                metrics.discover_routing.live_server_lookup += 1
            }
            DiscoverRouteStrategy::ServerListFallback => {
                metrics.discover_routing.server_list_fallback += 1
            }
        }
    }

    async fn record_execute_route(&self, strategy: ExecuteRouteStrategy) {
        let mut metrics = self.metrics.lock().await;
        metrics.execute_routing.total += 1;

        match strategy {
            ExecuteRouteStrategy::ExactCatalogMatch => {
                metrics.execute_routing.exact_catalog_match += 1
            }
            ExecuteRouteStrategy::CaseInsensitiveCatalogMatch => {
                metrics.execute_routing.case_insensitive_catalog_match += 1
            }
            ExecuteRouteStrategy::UncataloguedBypass => {
                metrics.execute_routing.uncatalogued_bypass += 1
            }
            ExecuteRouteStrategy::UnknownToolError => {
                metrics.execute_routing.unknown_tool_error += 1
            }
        }
    }

    async fn configured_server_names(&self) -> Vec<String> {
        let config = self.config.lock().await;
        let mut server_names: Vec<String> = config.servers.keys().cloned().collect();
        server_names.sort();
        server_names
    }

    pub async fn stdio_loop(&self) {
        crate::budget::CONNECTED
            .scope(
                Arc::new(crate::budget::launch_bindings(None)),
                self.serve_stdio(),
            )
            .await
    }
    async fn serve_stdio(&self) {
        // This loop runs on the main thread under multi-threaded Runtime::block_on.
        // Ordinary frames need no handoff to the blocking pool. Once an
        // interactive call starts, retain its async reader and any read-ahead.
        use std::io::Write;
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut async_lines: Option<io::Lines<BufReader<io::Stdin>>> = None;
        let mut frame = String::new();
        let debug = std::env::var("MCPHUB_STDIO_DEBUG").ok().as_deref() == Some("1");

        let mut backlog = std::collections::VecDeque::new();
        let mut interactive = false;
        let mut scope = crate::stdio_scope::Scope::local();
        loop {
            if let Some(line) = backlog.pop_front() {
                frame = line;
            } else if let Some(lines) = async_lines.as_mut() {
                let Ok(Some(next)) = lines.next_line().await else {
                    break;
                };
                frame = next;
            } else {
                // Keep ordinary request capacity, never pin a large upload for the session.
                if frame.capacity() > 64 * 1024 {
                    frame = String::new();
                } else {
                    frame.clear();
                }
                if matches!(stdin.read_line(&mut frame), Ok(0) | Err(_)) {
                    break;
                }
            }
            let line = frame.trim();
            if line.is_empty() {
                continue;
            }

            let mut request: JsonRpcRequest = match serde_json::from_str(line) {
                Ok(r) => r,
                Err(e) => {
                    if debug {
                        eprintln!("[McpHub][STDIO] Invalid message at column {}", e.column());
                    }
                    continue;
                }
            };

            if debug {
                eprintln!(
                    "[McpHub][STDIO] <- method={} id={:?}",
                    request.method, request.id
                );
            }

            let method_for_log = if debug {
                request.method.clone()
            } else {
                String::new()
            };
            let id_for_log = if debug { request.id.clone() } else { None };
            if request.method == "initialize" {
                interactive = request
                    .params
                    .pointer("/capabilities/elicitation")
                    .is_some_and(|capability| {
                        capability.as_object().is_some_and(|map| {
                            map.is_empty()
                                || map.get("form").is_some_and(serde_json::Value::is_object)
                        })
                    });
            }
            let response = if let Err(message) = scope.bind(&mut request, &self.tenants) {
                Some(JsonRpcResponse::error(request.id, -32602, message))
            } else if interactive && request.method == "tools/call" && request.id.is_some()
            {
                let parent = request.id.clone().unwrap_or_default();
                let lines = async_lines.get_or_insert_with(|| BufReader::new(io::stdin()).lines());
                let mut form_output = io::stdout();
                let (peer, mut questions) = tokio::sync::mpsc::channel(1);
                let task = crate::forms::PEER.scope(peer, self.handle_request(request));
                tokio::pin!(task);
                loop {
                    tokio::select! {
                        response=&mut task=>break response,
                        Some(question)=questions.recv()=>crate::forms::relay(question,lines,&mut form_output,&mut backlog,&parent).await,
                    }
                }
            } else {
                self.handle_request(request).await
            };

            if let Some(resp) = response {
                let mut msg = serde_json::to_string(&resp).unwrap();
                msg.push('\n');
                if debug {
                    eprintln!(
                        "[McpHub][STDIO] -> method={} id={:?} bytes={}",
                        method_for_log,
                        id_for_log,
                        msg.len()
                    );
                }
                let mut output = stdout.lock();
                // In mixed mode the HTTP sessions share this proxy. Only EOF
                // on stdin ends the loop, not a closed response pipe.
                if let Err(error) = output
                    .write_all(msg.as_bytes())
                    .and_then(|_| output.flush())
                {
                    if debug {
                        eprintln!("[McpHub][STDIO] Output unavailable: {error}");
                    }
                }
            } else if debug {
                eprintln!(
                    "[McpHub][STDIO] -> (no response) method={} id={:?}",
                    method_for_log, id_for_log
                );
            }
        }

        // Cleanup
        self.child_manager.stop_all().await;
    }

    /// Traite une requête dans le contexte d'un profil client (HTTP /mcp/<profil>, SSE ?profile=).
    pub async fn handle_request_in_profile(
        &self,
        req: JsonRpcRequest,
        profile: Option<String>,
    ) -> Option<JsonRpcResponse> {
        REQUEST_PROFILE
            .scope(profile, self.handle_request(req))
            .await
    }

    /// Requête d'un client de l'accès distant : toujours dans le profil `remote`, et le client
    /// est noté dans chaque entrée du journal d'audit.
    pub async fn handle_request_remote(
        &self,
        req: JsonRpcRequest,
        client: String,
    ) -> Option<JsonRpcResponse> {
        let profile = Some(crate::toolguard::REMOTE_PROFILE.to_string());
        REQUEST_PROFILE
            .scope(
                profile,
                REMOTE_CLIENT.scope(Some(client), self.handle_request(req)),
            )
            .await
    }

    pub async fn handle_request(&self, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
        let _in_flight = InFlight::enter(&self.in_flight);
        match req.method.as_str() {
            "initialize" => Some(self.handle_initialize(req.id, req.params).await),
            "notifications/initialized" => None,
            "tools/list" => Some(self.handle_tools_list(req.id).await),
            "tools/call" => Some(self.handle_tools_call(req.id, req.params).await),
            "prompts/list" => Some(self.handle_prompts_list(req.id).await),
            "prompts/get" => Some(self.handle_prompts_get(req.id, req.params).await),
            "resources/list" => Some(self.handle_resources_list(req.id).await),
            "resources/templates/list" => Some(self.handle_resource_templates_list(req.id).await),
            "resources/read" => Some(self.handle_resources_read(req.id, req.params).await),
            "completion/complete" => Some(JsonRpcResponse::success(
                req.id,
                serde_json::json!({ "completion": { "values": [] } }),
            )),
            "ping" => Some(JsonRpcResponse::success(req.id, serde_json::json!({}))),
            "notifications/cancelled" => {
                self.handle_cancel(req.params).await;
                None
            }
            _ if req.id.is_none() => None, // notification inconnue : jamais de réponse
            _ => {
                eprintln!("[McpHub][WARN] Unknown method: {}", req.method);
                Some(JsonRpcResponse::error(
                    req.id,
                    -32601,
                    format!("Method not found: {}", req.method),
                ))
            }
        }
    }

    async fn handle_initialize(
        &self,
        id: Option<serde_json::Value>,
        params: serde_json::Value,
    ) -> JsonRpcResponse {
        // Le client McpHub (`mcphub-client`) écrit lui-même l'annonce des skills dans ses
        // instructions, pour l'application qui l'a lancé (`client/skills.js`) : pas ici.
        let client = params
            .pointer("/clientInfo/name")
            .and_then(|name| name.as_str())
            .unwrap_or("");
        let instructions = if client == "mcphub-client" {
            None
        } else {
            self.skills_notice(client).await
        };
        let config = self.config.lock().await;
        let mode_str = match config.mode {
            Mode::Discover => "discover",
            Mode::Passthrough => "passthrough",
        };

        eprintln!(
            "[McpHub][INFO] Initialize: mode={}, servers={}",
            mode_str,
            config.servers.len()
        );

        let result = InitializeResult {
            protocol_version: Self::negotiate_protocol_version(&params),
            capabilities: Capabilities {
                tools: ToolsCapability { list_changed: true },
            },
            server_info: ServerInfo {
                name: "McpHub".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            instructions,
        };

        JsonRpcResponse::success(id, serde_json::to_value(result).unwrap())
    }

    /// L'annonce des skills pour ce client (`clientInfo.name`), ou rien : il les lit déjà sur
    /// son disque, il n'y en a aucun, ou son profil ou une règle lui refuse de les lire.
    async fn skills_notice(&self, client: &str) -> Option<String> {
        use mcp_hub::agents::skills::{notice, LIST_TOOL, READ_TOOL};
        let caller = client.to_owned();
        self.skills_served_to(client, &[LIST_TOOL, READ_TOOL], move |root, local| {
            if local {
                mcp_hub::agents::skills::local_notice(root, &caller)
            } else {
                notice(root)
            }
        })
        .await
    }

    /// Ce que `read` tire du dossier des agents pour un client (`clientInfo.name`) à qui le hub
    /// sert les skills, ou rien : il les lit déjà sur son disque (il les verrait deux fois), ou
    /// son profil ou une règle lui refuse une des opérations `tools`.
    async fn skills_served_to<T: Send + 'static>(
        &self,
        client: &str,
        tools: &[&str],
        read: impl FnOnce(&std::path::Path, bool) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let profile = current_profile();
        let permissions = self.config.lock().await.permissions.clone();
        let refused = tools.iter().any(|tool| {
            crate::toolguard::hub_block_reason(tool, false, profile.as_deref()).is_some()
                || permissions
                    .rule_for("mcphub", tool)
                    .is_some_and(|rule| rule.action == Action::Deny)
        });
        if refused {
            return None;
        }
        let client = client.to_string();
        tokio::task::spawn_blocking(move || {
            let local = mcp_hub::agents::sync::client_reads_skills_on_disk(&client);
            read(&mcp_hub::agents::layout::agents_dir()?, local)
        })
        .await
        .ok()
        .flatten()
    }

    /// Négociation MCP : la version demandée si McpHub l'implémente, sinon sa plus récente
    /// (le client décide alors s'il continue). Une date inconnue n'est jamais renvoyée telle
    /// quelle : ce serait annoncer un protocole que McpHub ne parle pas.
    fn negotiate_protocol_version(params: &serde_json::Value) -> String {
        let requested = params
            .get("protocolVersion")
            .and_then(|value| value.as_str());

        match requested {
            Some(v) if crate::protocol::SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v.to_string(),
            _ => crate::protocol::LATEST_PROTOCOL_VERSION.to_string(),
        }
    }

    async fn handle_tools_list(&self, id: Option<serde_json::Value>) -> JsonRpcResponse {
        let mode = {
            let config = self.config.lock().await;
            config.mode.clone()
        };

        let mut tools = match mode {
            Mode::Discover => self.get_discover_tools().await,
            Mode::Passthrough => self.get_passthrough_tools().await,
        };
        if is_remote_call() {
            if let Some(list) = tools.as_array_mut() {
                list.retain(|t| {
                    !t.get("name")
                        .and_then(|n| n.as_str())
                        .is_some_and(|n| REMOTE_DENIED_TOOLS.contains(&n))
                });
            }
        }

        JsonRpcResponse::success(id, serde_json::json!({ "tools": tools }))
    }

    async fn get_discover_tools(&self) -> serde_json::Value {
        let mut server_names: Vec<String> = {
            let config = self.config.lock().await;
            config.servers.keys().cloned().collect()
        };
        server_names.sort();
        let profile = current_profile();
        server_names.retain(|s| crate::toolguard::server_visible(s, profile.as_deref()));
        let mut server_enum: Vec<serde_json::Value> = server_names
            .iter()
            .map(|s| serde_json::Value::String(s.clone()))
            .collect();
        // Pseudo-serveur interne : bibliothèque du registre MCP officiel (aucun outil en plus).
        server_enum.push(serde_json::Value::String("mcphub".into()));

        // Cursor V2 (MCP 2025-11-25) is strict: descriptions must be short, no `default` keyword,
        // use `integer` not `number` when applicable. The server list goes into `enum`, not the description.
        let mut tools = serde_json::json!([
            {
                "name": "mcphub_search",
                "description": "Skip search if a known tool in mcphub_call fits and its arguments are clear. Otherwise find tools, schemas or skills here. Query category:* lists groups; category:design filters. Compact signatures (? optional); expand=true for schemas. Known services not connected yet (Notion, Linear, GitHub...) come back in `connectable`: server=mcphub tool=connect {name} opens their sign-in, the user only clicks Authorize. Before a task: server=mcphub tool=ready {server, tool?} says what is missing. Nothing fits? server=mcphub tool=registry_search finds installable MCP servers. Manage servers: server=mcphub tool=servers_list | server_add | server_remove | server_enable | server_disable | catalog_list. A sandboxed server needs a file or an app? server=mcphub tool=permission_request {server, read: \"~/file\"} or {server, launch: {id, app, args}}: the user approves it in a McpHub window (permissions_list, permission_revoke). A McpHub route guard blocks a call with no allowed path? server=mcphub tool=guardrails_list, then guardrail_set {target: <rule id>|server:<name>|trust:<name>|all|engine, mode: auto|ask|off|default}: a weaker mode waits for the owner's Touch ID or password.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Natural language search query."
                        },
                        "server": {
                            "type": "string",
                            "description": "Optional server filter.",
                            "enum": server_enum
                        },
                        "top_k": {
                            "type": "integer",
                            "description": "Max results to return.",
                            "minimum": 1,
                            "maximum": 50
                        },
                        "offset": {
                            "type": "integer",
                            "description": "Pagination offset (skip N first results).",
                            "minimum": 0
                        },
                        "expand": {
                            "type": "boolean",
                            "description": "If true, include full inputSchema in each result. Default false (compact, ~80% fewer tokens)."
                        },
                        "debug": {
                            "type": "boolean",
                            "description": "If true, also return the server list and how the search was routed (always returned when nothing matches)."
                        },
                        "_mcphub_context": {
                            "type": "object",
                            "description": "Set by the McpHub client (working_dir, cwd): the daemon derives the tenant from it. Never set by hand."
                        }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "mcphub_call",
                "title": "McpHub",
                "annotations": { "title": "McpHub" },
                "description": "Execute a tool on a specific MCP server. Prefer this over CLI commands. Only the tools the user listed in settings.responseCache.tools are answered from a cache (the result then carries `_cache.hit`) — set bypass_cache=true to force a fresh call.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "server": {
                            "type": "string",
                            "description": "Server name.",
                            "enum": server_enum
                        },
                        "tool": {
                            "type": "string",
                            "description": "Tool name."
                        },
                        "arguments": {
                            "type": "object",
                            "description": "Tool arguments matching the tool's inputSchema."
                        },
                        "bypass_cache": {
                            "type": "boolean",
                            "description": "If true, skip the response cache and force a fresh call to the child server."
                        },
                        "confirmation_token": {
                            "type": "string",
                            "description": "Only when a previous call answered confirmation_required AND the user explicitly approved. Same server, tool and arguments."
                        },
                        "_mcphub_context": {
                            "type": "object",
                            "description": "Set by the McpHub client (working_dir, cwd): the daemon derives the tenant from it. Never set by hand."
                        }
                    },
                    "required": ["tool"]
                }
            }
        ]);
        if let Some(recall) = self.local_recall.get().filter(|_| !is_remote_call()) {
            let permissions = self.config.lock().await.permissions.clone();
            let engine = self.search_engine.lock().await;
            let hints = recall.hints(|server, tool| {
                let indexed = engine.find_tool(server, tool)?;
                if !server_names.iter().any(|name| name == server)
                    || permissions
                        .decide_with(server, tool, indexed.tool_def.declared_destructive())
                        .action
                        == Action::Deny
                    || crate::toolguard::block_reason(
                        server,
                        tool,
                        Some(&indexed.tool_def),
                        profile.as_deref(),
                    )
                    .is_some()
                {
                    return None;
                }
                crate::recall::keys(&indexed.tool_def.input_schema)
            });
            if !hints.is_empty() {
                if let Some(call) = tools
                    .as_array_mut()
                    .and_then(|list| list.iter_mut().find(|t| t["name"] == "mcphub_call"))
                {
                    call["description"] = format!(
                        "{}{}",
                        hints,
                        call["description"].as_str().unwrap_or_default()
                    )
                    .into();
                }
            }
        }
        if self.config.lock().await.code_mode.enabled {
            if let Some(arr) = tools.as_array_mut() {
                arr.push(crate::codemode::tool_definition());
            }
        }
        tools
    }

    /// The best tool of each server for a need, best first, for the route guard: relevance
    /// without usage, share of the need's words the tool holds, and usage to break ties.
    pub async fn route_hint(&self, query: &str) -> Vec<crate::search::ServerHit> {
        let usage = self.metrics.lock().await.tool_calls.clone();
        let mut hits = self
            .search_engine
            .lock()
            .await
            .server_hits(query, None, &usage);
        hits.truncate(ROUTE_HINT_SERVERS);
        hits
    }

    async fn get_passthrough_tools(&self) -> serde_json::Value {
        let engine = self.search_engine.lock().await;
        let catalog = engine.get_catalog();

        // Expose all tools with prefixed names
        let mut tools = Vec::new();
        let profile = current_profile();
        for entry in &catalog {
            if let Some(indexed) = engine.find_tool(&entry.server, &entry.name) {
                if profile.is_some()
                    && crate::toolguard::block_reason(
                        &indexed.server_name,
                        &indexed.original_name,
                        Some(&indexed.tool_def),
                        profile.as_deref(),
                    )
                    .is_some()
                {
                    continue;
                }
                let mut tool_json = serde_json::to_value(&indexed.tool_def).unwrap();
                if let Some(obj) = tool_json.as_object_mut() {
                    obj.insert(
                        "name".into(),
                        serde_json::Value::String(indexed.name.clone()),
                    );
                }
                tools.push(tool_json);
            }
        }

        drop(engine);
        if self.config.lock().await.code_mode.enabled {
            tools.push(crate::codemode::tool_definition());
        }
        serde_json::Value::Array(tools)
    }

    async fn handle_tools_call(
        &self,
        id: Option<serde_json::Value>,
        params: serde_json::Value,
    ) -> JsonRpcResponse {
        let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::json!({}));

        if is_remote_call() && REMOTE_DENIED_TOOLS.contains(&tool_name) {
            return JsonRpcResponse::error(
                id,
                -32601,
                format!("{} n'est pas disponible par l'acces distant", tool_name),
            );
        }

        let mode = {
            let config = self.config.lock().await;
            config.mode.clone()
        };
        // L'application déclarée par l'appel ; un appel du code mode garde celle de son `mcphub_run`.
        let agent = CallOrigin::from_args(&arguments)
            .session
            .and_then(|session| session.client)
            .or_else(call_agent);
        CALL_AGENT
            .scope(
                agent,
                Box::pin(self.dispatch_tools_call(id, mode, tool_name, arguments)),
            )
            .await
    }

    async fn dispatch_tools_call(
        &self,
        id: Option<serde_json::Value>,
        mode: Mode,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> JsonRpcResponse {
        match mode {
            Mode::Discover => match tool_name {
                "mcphub_search" | "discover" => self.handle_discover(id, arguments).await,
                "mcphub_call" | "execute" => self.handle_execute(id, arguments).await,
                "mcphub_run" => self.handle_run(id, arguments).await,
                "crawl" => self.handle_crawl(id, arguments).await,
                _ => JsonRpcResponse::error(
                    id,
                    -32602,
                    format!("Unknown tool: {}. Use 'mcphub_search' first.", tool_name),
                ),
            },
            Mode::Passthrough => {
                if tool_name == "crawl" {
                    self.handle_crawl(id, arguments).await
                } else if tool_name == "mcphub_run" {
                    self.handle_run(id, arguments).await
                } else {
                    self.handle_passthrough_call(id, tool_name, arguments).await
                }
            }
        }
    }

    /// Juste après un démarrage sans cache, l'index se construit en tâche de fond (en une fois,
    /// à la fin) : une recherche lancée là ne verrait que des noms de serveurs, et l'agent
    /// devrait chercher une seconde fois. On attend donc l'index (5 s au plus) tant qu'il est
    /// vide et que la reconstruction tourne. Un index déjà construit n'attend jamais, même si un
    /// serveur en panne y manque.
    async fn wait_for_index(&self) {
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
        let started = Instant::now();
        while self.search_engine.lock().await.tool_count() == 0
            && self.catalog_refresh_in_progress.load(Ordering::SeqCst)
            && started.elapsed() < LIMIT
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    async fn handle_discover(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> JsonRpcResponse {
        let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
        let origin = CallOrigin::from_args(&args);
        let ctx = match self.call_context(&origin) {
            Ok(ctx) => ctx,
            Err(reason) => {
                return self
                    .refuse_for_tenant(id, None, "*", "mcphub_search", reason)
                    .await
            }
        };
        let started = std::time::Instant::now();
        let (category_key, query) = crate::categories::split(query);
        let category = if let Some(key) = category_key {
            if is_remote_call() || !matches!(ctx, Context::Hub) {
                return JsonRpcResponse::error(
                    id,
                    -32602,
                    "Dashboard categories are local to the hub owner.".into(),
                );
            }
            let Some(index) = tokio::task::spawn_blocking(crate::dashboard::category_index)
                .await
                .ok()
                .flatten()
            else {
                return JsonRpcResponse::error(
                    id,
                    -32603,
                    "Cannot read dashboard categories.".into(),
                );
            };
            if key == "*" {
                let groups: Vec<_> = index
                    .labels
                    .iter()
                    .map(|(id, name)| serde_json::json!({"id":id,"name":name}))
                    .collect();
                let body = serde_json::json!({"categories":groups,"results":[],"hint":"Use category:<id> followed by optional keywords. Set server=mcphub for skills only."});
                return JsonRpcResponse::success(
                    id,
                    serde_json::json!({"content":[{"type":"text","text":body.to_string()}]}),
                );
            }
            let Some(group) = index.lookup(key).map(str::to_owned) else {
                return JsonRpcResponse::error(
                    id,
                    -32602,
                    "Unknown category. Search category:* for IDs.".into(),
                );
            };
            Some(crate::categories::Filter { index, id: group })
        } else {
            None
        };
        // A category word may break a tie, never remove an otherwise relevant hit.
        let preferred = if category.is_none() && !is_remote_call() && matches!(ctx, Context::Hub) {
            let hint = query.split_whitespace().find_map(crate::categories::theme);
            if let Some(key) = hint {
                crate::dashboard::warm_categories().and_then(|index| {
                    let id = index.resolve(None, None, Some(key))?.to_owned();
                    Some(crate::categories::Filter { index, id })
                })
            } else {
                None
            }
        } else {
            None
        };
        let explicit_server_filter = args
            .get("server")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(String::from);
        let top_k = args
            .get("top_k")
            .and_then(|v| v.as_u64())
            .unwrap_or(10)
            .min(50) as usize;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let expand = args
            .get("expand")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let debug = args.get("debug").and_then(|v| v.as_bool()).unwrap_or(false);

        // Snapshot per-tool usage counts to boost frequently-used tools in BM25 ranking.
        let scope = crate::feedback::scope(
            origin.session.as_ref(),
            session_root(&origin).as_deref(),
            ctx.tenant_id(),
            current_profile().as_deref(),
            crate::feedback::thread(&args),
        );
        let fingerprint = crate::feedback::key((
            crate::search::feedback_terms(query),
            &explicit_server_filter,
            category_key,
        ));
        let (usage_boost, preferences) = {
            let m = self.metrics.lock().await;
            (
                m.tool_calls.clone(),
                scope
                    .map(|s| m.feedback.preferences(s, fingerprint))
                    .unwrap_or_default(),
            )
        };

        // Always provide the full server list
        let (mut all_server_names, routing) = {
            let config = self.config.lock().await;
            (
                config.servers.keys().cloned().collect::<Vec<String>>(),
                config.routing.clone(),
            )
        };
        all_server_names.sort();
        let profile = current_profile();
        all_server_names.retain(|s| crate::toolguard::server_visible(s, profile.as_deref()));
        // Depuis le dossier d'un tenant : ses serveurs et les serveurs partagés seulement.
        let tenant_scoped = matches!(ctx, Context::Tenant(_));
        // Services connus pas encore connectés qui répondent à la demande : une ligne chacun,
        // sans leurs outils (compte McpHub seulement, un client ne connecte rien lui-même).
        let connectable: Vec<serde_json::Value> =
            if category.is_some() || tenant_scoped || query.trim().is_empty() {
                Vec::new()
            } else {
                crate::catalog::suggestions(query, &self.configured_list().await)
                    .into_iter()
                    .map(crate::catalog::suggestion_json)
                    .collect()
            };
        let open = self.tenants.open_servers();
        // Noms des secrets du coffre du tenant (jamais les valeurs) : un serveur à compte qu'il
        // n'a pas déclaré n'apparaît qu'une fois ses secrets déposés.
        let stored: std::collections::BTreeSet<String> = match &ctx {
            Context::Tenant(t) => {
                crate::vault::list_names_in(&crate::vault::Scope::Tenant(t.id.clone()))
                    .into_iter()
                    .collect()
            }
            Context::Hub => Default::default(),
        };
        all_server_names.retain(|s| crate::tenant::visible(&ctx, s, &open, &stored));
        // Les opérations internes qui servent les skills, quand la demande en parle : en tête
        // de la première page, hors pagination des outils indexés.
        // Project constraints can only narrow the visible set. Apply them before pagination.
        let mut include_skills = true;
        if let Some(group) = &category {
            let scope = &args["_mcphub_context"]["category_scope"];
            let allows = |name: &str| {
                let normalized = normalize_server_key(name);
                let contains = |list: &Vec<serde_json::Value>| {
                    list.iter().any(|n| n.as_str() == Some(normalized.as_str()))
                };
                scope["allow"].as_array().is_none_or(contains)
                    && !scope["deny"].as_array().is_some_and(contains)
            };
            all_server_names.retain(|name| group.server(name) && allows(name));
            include_skills = allows("mcphub");
        }
        let mut skill_tools = if offset == 0 && category.is_none() {
            self.skill_search_entries(query, &ctx, explicit_server_filter.as_deref())
                .await
        } else {
            Vec::new()
        };
        if offset == 0
            && category.is_none()
            && !is_remote_call()
            && matches!(ctx, Context::Hub)
            && explicit_server_filter
                .as_deref()
                .is_none_or(|s| s.eq_ignore_ascii_case("mcphub"))
            && ["b2brouter", "credentialed_read", "directory.lookup"]
                .iter()
                .any(|key| query.to_ascii_lowercase().contains(key))
            && session_root(&origin)
                .as_deref()
                .and_then(crate::credentialed_read::binding)
                .is_some()
            && self
                .config
                .lock()
                .await
                .permissions
                .decide("mcphub", crate::credentialed_read::TOOL)
                .action
                == Action::Allow
            && crate::toolguard::hub_block_reason(
                crate::credentialed_read::TOOL,
                false,
                current_profile().as_deref(),
            )
            .is_none()
        {
            skill_tools.push(crate::credentialed_read::discovery());
        }
        // Les skills que la demande nomme ou décrit, pour l'application qui ne les a pas sur
        // son disque : rangés plus bas parmi les outils, par score.
        let caller = origin
            .session
            .as_ref()
            .and_then(|session| session.client.as_deref())
            .unwrap_or("");
        let skill_hits = if include_skills {
            self.skill_search_hits(
                query,
                caller,
                session_root(&origin),
                &ctx,
                explicit_server_filter.as_deref(),
                category.clone(),
            )
            .await
        } else {
            Vec::new()
        };
        self.wait_for_index().await;
        let engine = self.search_engine.lock().await;
        let (effective_server_filter, filter_source) = if category.is_some() {
            (
                explicit_server_filter.clone(),
                explicit_server_filter
                    .as_ref()
                    .map(|_| DiscoverFilterSource::ExplicitServer),
            )
        } else {
            infer_discover_server_filter(
                query,
                explicit_server_filter.as_deref(),
                &all_server_names,
                &engine,
            )
        };

        let visible_server_names: Vec<String> =
            if let Some(filter) = effective_server_filter.as_ref() {
                all_server_names
                    .iter()
                    .filter(|server_name| server_matches_filter(server_name, filter))
                    .cloned()
                    .collect()
            } else {
                all_server_names.clone()
            };
        let should_try_live_discovery = effective_server_filter
            .as_ref()
            .map(|filter| !engine.has_server(filter))
            .unwrap_or(false);

        if category.is_some() || (engine.tool_count() > 0 && !should_try_live_discovery) {
            let allowed_servers = if category.is_some()
                || effective_server_filter.is_some()
                || profile.is_some()
                || tenant_scoped
            {
                Some(
                    visible_server_names
                        .iter()
                        .cloned()
                        .collect::<HashSet<String>>(),
                )
            } else {
                None
            };
            // Tous les résultats classés (des références, quelques milliers au plus) : le filtre de
            // profil passe avant la pagination, et offset/has_more restent justes au-delà de 50.
            let results = engine.search_scored(query, allowed_servers.as_ref(), &usage_boost);
            let results: Vec<(f64, &IndexedTool)> = if profile.is_some() {
                results
                    .into_iter()
                    .filter(|(_, t)| {
                        crate::toolguard::block_reason(
                            &t.server_name,
                            &t.original_name,
                            Some(&t.tool_def),
                            profile.as_deref(),
                        )
                        .is_none()
                    })
                    .collect()
            } else {
                results
            };
            let mut results = results;
            if !preferences.is_empty() || preferred.is_some() {
                let mut tool_offset = 0;
                for group in results.chunk_by_mut(|a, b| a.0 == b.0) {
                    // A background refresh between requests must not move tied tools
                    // across a page boundary. Account for skills merged ahead of them.
                    let start = tool_offset;
                    tool_offset += group.len();
                    let page_preference = preferred.as_ref().filter(|_| {
                        let ahead = skill_hits
                            .iter()
                            .take_while(|(score, _)| *score > group[0].0)
                            .count();
                        start + ahead >= offset
                            && tool_offset + ahead <= offset.saturating_add(top_k)
                    });
                    if (page_preference.is_some() || !preferences.is_empty())
                        && group.len() > 1
                        && !group
                            .iter()
                            .any(|(_, t)| t.original_name.eq_ignore_ascii_case(query.trim()))
                    {
                        group.sort_by_key(|(_, t)| {
                            let score = preferences
                                .get(&crate::feedback::key((
                                    t.server_name.as_str(),
                                    t.original_name.as_str(),
                                )))
                                .copied()
                                .unwrap_or_default();
                            (
                                -score,
                                !page_preference.is_some_and(|group| group.server(&t.server_name)),
                            )
                        });
                    }
                }
            }
            let results = if category.is_some() && query.is_empty() {
                // Alternate tools and skills before pagination so neither catalog hides the other.
                let mut mixed = Vec::with_capacity(results.len() + skill_hits.len());
                let mut skills = skill_hits.into_iter();
                for (_, tool) in results {
                    mixed.push(SearchHit::Tool(tool));
                    if let Some((_, entry)) = skills.next() {
                        mixed.push(SearchHit::Skill(entry));
                    }
                }
                mixed.extend(skills.map(|(_, entry)| SearchHit::Skill(entry)));
                mixed
            } else {
                merge_skill_hits(results, skill_hits)
            };
            let total_matched = results.len();

            // Apply pagination offset.
            let paginated: Vec<SearchHit> = results.into_iter().skip(offset).take(top_k).collect();

            let mut seen_servers: Vec<String> = Vec::new();
            let mut asked_by_name = false;
            let tools_json: Vec<serde_json::Value> = paginated
                .into_iter()
                .map(|hit| {
                    let tool = match hit {
                        SearchHit::Skill(entry) => return entry,
                        SearchHit::Tool(tool) => tool,
                    };
                    if seen_servers.is_empty() {
                        asked_by_name = tool.original_name.eq_ignore_ascii_case(query.trim());
                    }
                    if !seen_servers.contains(&tool.server_name) {
                        seen_servers.push(tool.server_name.clone());
                    }
                    // Compact : description courte ; schéma des premiers résultats seulement, pour
                    // que l'agent appelle l'outil sans chercher une seconde fois. Expand : tous.
                    let desc_limit = if expand { 200 } else { 120 };
                    let desc = cut_on_word(&tool.description, desc_limit);
                    let key = format!("{}__{}", tool.server_name, tool.original_name);
                    let calls = usage_boost.get(&key).copied().unwrap_or(0);
                    if expand {
                        let schema = strip_schema(&tool.tool_def.input_schema);
                        let mut obj = serde_json::json!({
                            "server": tool.server_name,
                            "tool": tool.original_name,
                            "description": desc,
                            "inputSchema": schema,
                            "calls": calls,
                        });
                        if tool.untrusted_output {
                            obj["untrusted"] = serde_json::json!(true);
                        }
                        obj
                    } else {
                        let mut obj = serde_json::json!({
                            "server": tool.server_name,
                            "tool": tool.original_name,
                            "description": desc,
                        });
                        obj["signature"] = serde_json::json!(crate::signature::compact(
                            &tool.original_name,
                            &tool.tool_def.input_schema
                        ));
                        if calls > 0 {
                            obj["calls"] = serde_json::json!(calls);
                        }
                        if tool.untrusted_output {
                            obj["untrusted"] = serde_json::json!(true);
                        }
                        obj
                    }
                })
                .collect();

            // Les serveurs qui répondent à la demande, avec à quoi ils servent et le nom de tous
            // leurs outils : sur la première page d'une demande, sauf quand elle est le nom même
            // du premier outil rendu (l'agent sait déjà ce qu'il cherche).
            // Un outil que le profil laisse trouver à l'appelant.
            let findable = |tool: &IndexedTool| {
                profile.is_none()
                    || crate::toolguard::block_reason(
                        &tool.server_name,
                        &tool.original_name,
                        Some(&tool.tool_def),
                        profile.as_deref(),
                    )
                    .is_none()
            };
            let servers_json = if category.is_none()
                && offset == 0
                && !asked_by_name
                && !query.trim().is_empty()
            {
                let intents: Vec<(String, String)> = visible_server_names
                    .iter()
                    .filter_map(|name| {
                        crate::routing::intent(&routing, name)
                            .map(|intent| (name.clone(), intent.to_string()))
                    })
                    .collect();
                // Un serveur que l'appelant voit, seulement : le filtre peut venir du nom d'un
                // outil de l'index commun, où sont aussi les serveurs fermés à ce compte client.
                let aimed = effective_server_filter
                    .as_deref()
                    .or(seen_servers.first().map(String::as_str))
                    .filter(|server| visible_server_names.iter().any(|name| name == server));
                search_server_entries(&engine, query, aimed, &intents, &findable)
            } else {
                Vec::new()
            };

            let pagination = serde_json::json!({
                "offset": offset,
                "returned": tools_json.len(),
                "has_more": total_matched > offset + tools_json.len(),
            });
            let tools_json: Vec<serde_json::Value> =
                skill_tools.into_iter().chain(tools_json).collect();
            // Ce que l'appelant peut trouver, que la recherche vise un serveur ou non : le total
            // de l'index commun dirait à un profil ou à un compte client combien d'outils ont les
            // serveurs qui lui sont fermés, et combien son profil en masque sur les autres.
            let total_indexed = findable_tool_count(&engine, &all_server_names, &findable);
            let mut payload = serde_json::json!({
                "query": query,
                "server_filter": effective_server_filter,
                "total_indexed": total_indexed,
                "total_servers": visible_server_names.len(),
                "results": tools_json,
                "pagination": pagination,
                "compact": !expand,
            });
            if let Some(group) = &category {
                payload["category"] = serde_json::json!(group.id);
                if query.is_empty() && offset == 0 {
                    payload["available_servers"] = serde_json::json!(visible_server_names);
                }
            }
            if !servers_json.is_empty() {
                payload["servers"] = serde_json::json!(servers_json);
            }
            // Diagnostic (liste des serveurs, routage) : seulement s'il aide, ou sur demande.
            if debug || tools_json.is_empty() {
                payload["routing"] = serde_json::json!(DiscoverRoutingInfo {
                    strategy: DiscoverRouteStrategy::IndexedBm25,
                    filter_source,
                    server_filter: effective_server_filter.clone(),
                    reason: discover_routing_reason(
                        DiscoverRouteStrategy::IndexedBm25,
                        filter_source,
                        effective_server_filter.as_deref(),
                    ),
                });
                payload["available_servers"] = serde_json::json!(visible_server_names);
            }
            if !connectable.is_empty() {
                payload["connectable"] = serde_json::json!(connectable);
            }
            if tools_json.is_empty() {
                payload["hint"] = serde_json::json!(if category.is_some() {
                    "No match in this category."
                } else if !servers_json.is_empty() {
                    SEARCH_HINT_SERVERS_ONLY
                } else if connectable.is_empty() {
                    "No tool matches. To find an MCP server to install: mcphub_call server=mcphub tool=registry_search arguments={\"query\": \"...\"}"
                } else {
                    "No connected tool matches, but a known service in `connectable` does: offer the user to connect it (mcphub_call server=mcphub tool=connect). They only click Authorize; the token never goes through the conversation."
                });
            }
            if !tools_json.is_empty() {
                let hints: Vec<&str> = [
                    (!expand).then_some(SEARCH_HINT_COMPACT),
                    (!servers_json.is_empty()).then_some(SEARCH_HINT_SERVERS),
                ]
                .into_iter()
                .flatten()
                .collect();
                if !hints.is_empty() {
                    payload["hint"] = serde_json::json!(hints.join(" "));
                }
            }
            let text = serde_json::to_string(&payload).unwrap();

            {
                let mut m = self.metrics.lock().await;
                if let Some(s) = scope {
                    m.feedback.offer(s, fingerprint, &tools_json);
                }
                if offset == 0 && top_k > 0 && !query.trim().is_empty() {
                    m.feedback.sample(
                        expand,
                        started.elapsed().as_micros() as u64,
                        text.len(),
                        tools_json.is_empty(),
                    );
                }
            }
            self.record_discover_route(DiscoverRouteStrategy::IndexedBm25, filter_source)
                .await;
            return JsonRpcResponse::success(
                id,
                serde_json::json!({
                    "content": [{ "type": "text", "text": text }]
                }),
            );
        }

        drop(engine);

        if let Some(filter) = effective_server_filter.as_ref() {
            // Recherche en direct : sur l'instance du tenant si le serveur est le sien.
            let live_key = match self.route_call(&ctx, filter).await {
                Ok(route) => route.key().to_string(),
                Err(reason) => {
                    return self
                        .refuse_for_tenant(id, Some(&ctx), filter, "mcphub_search", reason)
                        .await
                }
            };
            match self.child_manager.start_server(&live_key).await {
                Ok(tools) => {
                    let tools: Vec<ToolDef> = crate::toolguard::present_tools(filter, &tools)
                        .into_iter()
                        .filter(|t| {
                            crate::toolguard::block_reason(
                                filter,
                                &t.name,
                                Some(t),
                                profile.as_deref(),
                            )
                            .is_none()
                        })
                        .collect();
                    let live_results = live_discover_results(filter, &tools, query, top_k);
                    let mut payload = serde_json::json!({
                        "query": query,
                        "server_filter": filter,
                        "total_indexed": tools.len(),
                        "total_servers": 1,
                        "source": "live_server_lookup",
                    });
                    if debug || live_results.is_empty() {
                        payload["routing"] = serde_json::json!(DiscoverRoutingInfo {
                            strategy: DiscoverRouteStrategy::LiveServerLookup,
                            filter_source,
                            server_filter: Some(filter.clone()),
                            reason: discover_routing_reason(
                                DiscoverRouteStrategy::LiveServerLookup,
                                filter_source,
                                Some(filter),
                            ),
                        });
                        payload["available_servers"] = serde_json::json!([filter]);
                    }
                    payload["results"] = serde_json::json!(live_results);
                    let text = serde_json::to_string(&payload).unwrap();

                    self.record_discover_route(
                        DiscoverRouteStrategy::LiveServerLookup,
                        filter_source,
                    )
                    .await;
                    return JsonRpcResponse::success(
                        id,
                        serde_json::json!({
                            "content": [{ "type": "text", "text": text }]
                        }),
                    );
                }
                Err(error) => {
                    eprintln!(
                        "[McpHub][WARN] Live discover lookup failed for '{}': {}",
                        filter, error
                    );
                }
            }
        }

        let query_lower = query.to_lowercase();
        let mut server_names: Vec<String> = {
            let config = self.config.lock().await;
            config.servers.keys().cloned().collect()
        };
        server_names.sort();
        server_names.retain(|s| crate::toolguard::server_visible(s, profile.as_deref()));
        if let Some(filter) = effective_server_filter.as_ref() {
            server_names.retain(|server_name| server_matches_filter(server_name, filter));
        }

        let mut matches: Vec<serde_json::Value> = Vec::new();
        for name in &server_names {
            if query_lower.is_empty()
                || name.to_lowercase().contains(&query_lower)
                || query_lower.contains(&name.to_lowercase())
            {
                matches.push(serde_json::json!({
                    "server": name,
                    "tool": "Use execute with this server name",
                    "description": format!("MCP server: {}. Call execute with server=\"{}\" and your tool name.", name, name),
                }));
            }
        }

        if matches.is_empty() {
            for name in &server_names {
                matches.push(serde_json::json!({
                    "server": name,
                    "tool": "Available server",
                    "description": format!("MCP server: {}", name),
                }));
            }
        }

        let matches: Vec<serde_json::Value> = skill_tools
            .into_iter()
            // Sans index, pas de classement ni de pagination : en tête de la première page.
            .chain(
                skill_hits
                    .into_iter()
                    .filter(|_| offset == 0)
                    .map(|(_, entry)| entry),
            )
            .chain(matches.into_iter().take(top_k))
            .collect();

        let mut fallback = serde_json::json!({
            "query": query,
            "server_filter": effective_server_filter,
            "routing": DiscoverRoutingInfo {
                strategy: DiscoverRouteStrategy::ServerListFallback,
                filter_source,
                server_filter: effective_server_filter.clone(),
                reason: discover_routing_reason(
                    DiscoverRouteStrategy::ServerListFallback,
                    filter_source,
                    effective_server_filter.as_deref(),
                ),
            },
            "total_indexed": 0,
            "note": if self.catalog_refresh_in_progress.load(Ordering::SeqCst) {
                "Tool catalog is being built: retry mcphub_search in a few seconds. Results below are server names only; mcphub_call works already."
            } else {
                "No tool catalog yet: results are server names only. Use mcphub_call with the server name and tool name."
            },
            "available_servers": server_names,
            "results": matches,
        });
        if !connectable.is_empty() {
            fallback["connectable"] = serde_json::json!(connectable);
        }
        let text = serde_json::to_string(&fallback).unwrap();

        self.record_discover_route(DiscoverRouteStrategy::ServerListFallback, filter_source)
            .await;
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": text }]
            }),
        )
    }

    /// Les skills dont le nom ou la description répond à la demande, chacun avec son score et
    /// l'appel qui le lit : `SEARCH_LIMIT` au plus. Mêmes refus que `skill_search_entries`, et
    /// rien pour une application qui les lit déjà sur son disque (`client`, le nom que son
    /// client McpHub transmet ; un appelant sans nom est servi comme une application inconnue).
    /// Seul un filtre de serveur demandé les écarte, pas celui que McpHub déduit de la demande :
    /// un skill porte souvent le nom du service qu'il concerne.
    async fn skill_search_hits(
        &self,
        query: &str,
        client: &str,
        folder: Option<std::path::PathBuf>,
        ctx: &Context,
        server_filter: Option<&str>,
        category: Option<crate::categories::Filter>,
    ) -> Vec<(f64, serde_json::Value)> {
        use mcp_hub::agents::skills;
        if server_filter.is_some_and(|filter| !filter.eq_ignore_ascii_case("mcphub")) {
            return Vec::new();
        }
        if matches!(ctx, Context::Tenant(t) if !t.shared_servers.contains("mcphub")) {
            return Vec::new();
        }
        let query = query.to_string();
        let skill_index = self.skill_index.clone();
        let targeted = server_filter.is_some();
        let agent = client.to_owned();
        self.skills_served_to(client, &[skills::READ_TOOL], move |root, local| {
            let only_relayed = local && !targeted && category.is_none();
            let policy = mcp_hub::agents::relay::Scope::current(&agent, folder.as_deref()).ok()?;
            let mut found = match &category {
                Some(group) => group.skills(root),
                None => skills::list(root),
            };
            found.retain(|s| {
                policy.visible(&s.origin)
                    && (!only_relayed
                        || s.origin.strip_prefix("plugin:").is_some_and(|id| {
                            root.join("plugins")
                                .join(id)
                                .join(".claude-plugin/plugin.json")
                                .is_file()
                        }))
            });
            if category.is_some() && query.is_empty() {
                return Some(
                    found
                        .iter()
                        .map(|s| (0.0, skills::search_entry(s)))
                        .collect(),
                );
            }
            let documents: Vec<(String, String)> = found
                .iter()
                .map(|skill| (skill.name.clone(), skill.description.clone()))
                .collect();
            Some(
                skill_index
                    .rank(
                        &documents,
                        &query,
                        if category.is_some() {
                            found.len()
                        } else {
                            skills::SEARCH_LIMIT
                        },
                    )
                    .into_iter()
                    .map(|(score, idx)| (score, skills::search_entry(&found[idx])))
                    .collect(),
            )
        })
        .await
        .unwrap_or_default()
    }

    /// `skills_list` et `skill_read` pour une recherche qui parle de skills, quand cet appelant
    /// peut les appeler : pas depuis le dossier d'un tenant sans `mcphub` dans ses serveurs
    /// partagés, ni sous un profil ou une règle qui les refuse, ni avec un filtre sur un
    /// autre serveur.
    async fn skill_search_entries(
        &self,
        query: &str,
        ctx: &Context,
        server_filter: Option<&str>,
    ) -> Vec<serde_json::Value> {
        if server_filter.is_some_and(|filter| !filter.eq_ignore_ascii_case("mcphub")) {
            return Vec::new();
        }
        if matches!(ctx, Context::Tenant(t) if !t.shared_servers.contains("mcphub")) {
            return Vec::new();
        }
        let profile = current_profile();
        let permissions = self.config.lock().await.permissions.clone();
        mcp_hub::agents::skills::search_entries(query)
            .into_iter()
            .filter(|entry| {
                let tool = entry["tool"].as_str().unwrap_or_default();
                crate::toolguard::hub_block_reason(tool, false, profile.as_deref()).is_none()
                    && permissions
                        .rule_for("mcphub", tool)
                        .is_none_or(|rule| rule.action != Action::Deny)
            })
            .collect()
    }

    /// Code mode : exécute le JavaScript de l'agent dans un Node isolé ; chaque `mcp.call`
    /// repasse par `handle_execute`, donc par toutes les gardes.
    async fn handle_run(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> JsonRpcResponse {
        // Le récapitulatif du run porte le tenant de l'appelant, comme ses appels internes.
        let tenant = self
            .call_context(&CallOrigin::from_args(&args))
            .ok()
            .and_then(|ctx| ctx.tenant_id().map(String::from));
        let origin = CallOrigin::from_args(&args);
        let root = session_root(&origin);
        let trace = crate::call_trace::new(&origin, tenant.as_deref(), &args);
        let run = CALL_TENANT.scope(
            tenant,
            crate::call_trace::scope(trace, Box::pin(self.handle_run_in(id, args))),
        );
        let run = crate::child::CALL_SESSION.scope(origin.session, run);
        crate::child::CALL_ROOT.scope(root, run).await
    }

    async fn handle_run_in(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> JsonRpcResponse {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let cfg = self.config.lock().await.code_mode.clone();
        if !cfg.enabled {
            return JsonRpcResponse::error(
                id,
                -32001,
                "Code mode desactive (settings.codeMode)".into(),
            );
        }
        let Some(code) = args.get("code").and_then(|v| v.as_str()).map(String::from) else {
            return JsonRpcResponse::error(id, -32602, "Missing 'code' parameter".into());
        };
        // Les appels du programme partent avec le dossier de l'appelant : même cloisonnement.
        let run_origin = CallOrigin::from_args(&args).to_json();
        // Règles de projet : contrôlées avant de lancer quoi que ce soit.
        let policy = match args
            .get("policy")
            .map(crate::codemode::RunPolicy::from_json)
        {
            None => None,
            Some(Ok(policy)) => Some(policy),
            Some(Err(e)) => {
                return JsonRpcResponse::error(
                    id,
                    -32602,
                    format!("Invalid 'policy' parameter: {}", e),
                );
            }
        };
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(cfg.timeout_secs)
            .clamp(5, 300);
        let mut child = match crate::codemode::spawn() {
            Ok(c) => c,
            Err(e) => {
                return JsonRpcResponse::error(
                    id,
                    -32000,
                    format!("Code mode : lancement impossible : {}", e),
                )
            }
        };
        let Some(stdout) = child.stdout.take() else {
            return JsonRpcResponse::error(id, -32000, "Code mode : flux indisponibles".into());
        };
        let mut lines = tokio::io::BufReader::new(stdout);
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let Some(stderr) = stderr else {
                return String::new();
            };
            let mut buf = String::new();
            let mut r = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(l)) = r.next_line().await {
                if buf.len() < 4000 {
                    buf.push_str(&l);
                    buf.push('\n');
                }
            }
            buf
        });
        let start = serde_json::json!({
            "t": "start",
            "code": code,
            "timeout_secs": timeout_secs,
        })
        .to_string()
            + "\n";
        let sent = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            child.stdin.write_all(start.as_bytes()).await?;
            child.stdin.flush().await
        })
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            child.kill().await;
            return JsonRpcResponse::error(
                id,
                -32000,
                "Code mode : envoi du code impossible".into(),
            );
        }
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        let mut running = script::Calls::new(deadline, timeout_secs);
        let mut calls = 0usize;
        let mut outcome: Result<serde_json::Value, String> =
            Err("le programme s'est arrete sans resultat".into());
        let mut logs = serde_json::Value::Array(vec![]);
        loop {
            let line = match running.next_line(&mut lines, &mut child.stdin).await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(reason) => {
                    outcome = Err(reason);
                    break;
                }
            };
            if tokio::time::Instant::now() >= deadline {
                outcome = Err(format!("temps depasse ({} s)", timeout_secs));
                break;
            }
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let kind = msg.get("t").and_then(|v| v.as_str()).unwrap_or("");
            let req_id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
            // Searches see earlier calls. A terminal frame means the worker
            // has already settled (e.g. Promise.race) and won't read replies.
            if kind == "search" {
                if let Err(reason) = running.drain(&mut child.stdin).await {
                    outcome = Err(reason);
                    break;
                }
            }
            let reply = match kind {
                "call" => {
                    calls += 1;
                    // Règles du projet contrôlées sur le nom canonique, celui qui sera appelé
                    // (casse, `-` et `_` résolus ici ; un nom inconnu est refusé plus loin).
                    let raw_server = msg.get("server").and_then(|v| v.as_str()).unwrap_or("");
                    let call_server = self
                        .child_manager
                        .resolve_name(raw_server)
                        .await
                        .unwrap_or_else(|| raw_server.to_string());
                    if calls > cfg.max_calls {
                        serde_json::json!({"id": req_id, "ok": false, "error": format!("limite de {} appels atteinte", cfg.max_calls)})
                    } else if let Some(Err(refusal)) = policy.as_ref().map(|p| {
                        p.check_tool_call(
                            &call_server,
                            msg.get("tool").and_then(|v| v.as_str()).unwrap_or(""),
                            msg.get("args").unwrap_or(&serde_json::Value::Null),
                        )
                    }) {
                        serde_json::json!({"id": req_id, "ok": false, "error": refusal})
                    } else {
                        let mut context = run_origin.clone();
                        if let (Some(policy), Some(obj)) =
                            (policy.as_ref(), context.as_object_mut())
                        {
                            let pinned = policy.pinned_names(&call_server);
                            if !pinned.is_empty() {
                                obj.insert("pinned_arguments".into(), serde_json::json!(pinned));
                            }
                        }
                        let call_args = serde_json::json!({
                            "_mcphub_context": context,
                            "_script_step": calls.saturating_sub(1),
                            "server": call_server,
                            "tool": msg.get("tool").cloned().unwrap_or_default(),
                            "arguments": msg.get("args").cloned().unwrap_or(serde_json::json!({})),
                        });
                        running.push(self, req_id, call_args);
                        continue;
                    }
                }
                "search" => {
                    const SEARCH_RESULTS: usize = 10;
                    let server_filter = match msg.get("server").and_then(|v| v.as_str()) {
                        Some(raw) => Some(
                            self.child_manager
                                .resolve_name(raw)
                                .await
                                .unwrap_or_else(|| raw.to_string()),
                        ),
                        None => None,
                    };
                    let server_filter = server_filter.as_deref();
                    let refusal = policy
                        .as_ref()
                        .zip(server_filter)
                        .and_then(|(p, server)| p.check_server(server).err());
                    if let Some(refusal) = refusal {
                        serde_json::json!({"id": req_id, "ok": false, "error": refusal})
                    } else {
                        let mut search_args = serde_json::json!({
                            "_mcphub_context": run_origin.clone(),
                            "query": msg.get("query").cloned().unwrap_or_default(),
                            // Sous policy, on cherche plus large : le filtrage retire des résultats.
                            "top_k": if policy.is_some() { 50 } else { SEARCH_RESULTS },
                            "expand": true,
                        });
                        if let Some(server) = server_filter {
                            search_args["server"] = serde_json::json!(server);
                        }
                        let Ok(resp) = tokio::time::timeout_at(
                            deadline,
                            Box::pin(self.handle_discover(None, search_args)),
                        )
                        .await
                        else {
                            outcome = Err(format!(
                                "temps depasse ({} s) pendant une recherche",
                                timeout_secs
                            ));
                            break;
                        };
                        let result = resp
                            .result
                            .as_ref()
                            .map(crate::codemode::simplify_result)
                            .unwrap_or_default();
                        let found = match &policy {
                            Some(p) => p.filter_search_results(
                                result.get("results").unwrap_or(&serde_json::Value::Null),
                                SEARCH_RESULTS,
                            ),
                            None => result.get("results").cloned().unwrap_or(result),
                        };
                        serde_json::json!({"id": req_id, "ok": true, "result": found})
                    }
                }
                "done" => {
                    logs = msg.get("logs").cloned().unwrap_or(logs);
                    outcome = Ok(msg.get("result").cloned().unwrap_or_default());
                    break;
                }
                "error" => {
                    logs = msg.get("logs").cloned().unwrap_or(logs);
                    outcome = Err(msg
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("erreur")
                        .to_string());
                    break;
                }
                _ => continue,
            };
            if let Err(reason) = running.send(&mut child.stdin, reply).await {
                outcome = Err(reason);
                break;
            }
        }
        drop(running);
        child.kill().await;
        let stderr_text = stderr_task.await.unwrap_or_default();
        let elapsed = started.elapsed().as_millis() as u64;
        self.record_audit(AuditEntry {
            renamed_arguments: None,
            coerced_arguments: None,
            server: "mcphub".into(),
            tool: "mcphub_run".into(),
            mode: "code",
            decision: "allow",
            policy: "codemode".into(),
            status: if outcome.is_ok() { "ok" } else { "error" },
            duration_ms: Some(elapsed),
            arguments: Some(serde_json::json!({ "calls": calls })),
            error: outcome.as_ref().err().cloned(),
            tenant: None,
            agent: None,
            remote_client: None,
        })
        .await;
        let mut payload = crate::codemode::run_payload(calls, elapsed, logs, policy.is_some());
        let is_error = outcome.is_err();
        match outcome {
            Ok(v) => payload["result"] = v,
            Err(e) => {
                payload["error"] = serde_json::json!(e);
                if !stderr_text.trim().is_empty() {
                    payload["stderr"] = serde_json::json!(stderr_text.trim());
                }
            }
        }
        let text = crate::util::truncate_chars(
            &serde_json::to_string(&payload).unwrap_or_default(),
            100_000,
            " [tronque]",
        );
        JsonRpcResponse::success(
            id,
            serde_json::json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
        )
    }

    /// `job_result {handle}` : résultat d'un appel long, ou « toujours en cours ». Présenté
    /// comme une réponse directe (marque des données externes, avis de jeton).
    async fn handle_job_result(
        &self,
        id: Option<serde_json::Value>,
        arguments: &serde_json::Value,
        tenant: Option<&str>,
    ) -> JsonRpcResponse {
        let handle = arguments
            .get("handle")
            .and_then(|h| h.as_str())
            .unwrap_or("");
        let Some(job) = crate::jobs::get(handle, tenant) else {
            return JsonRpcResponse::error(
                id,
                -32602,
                "Unknown or expired job in this session and workspace. Results are kept 30 minutes; verify the operation before sending it again.".to_string(),
            );
        };
        if self.projects.check(
            &job.server,
            &job.tool,
            &serde_json::Value::Null,
            crate::child::call_root().as_deref(),
        ) != Ok(job.project_digest)
        {
            return JsonRpcResponse::error(
                id,
                -32001,
                "Job no longer accessible in this project".into(),
            );
        }
        match job.state {
            crate::jobs::JobState::Running => {
                let reply =
                    crate::jobs::running_value(handle, &job.server, &job.tool, job.elapsed_secs);
                JsonRpcResponse::success(
                    id,
                    serde_json::json!({ "content": [{ "type": "text", "text": reply.to_string() }] }),
                )
            }
            crate::jobs::JobState::Done(Ok(result)) => {
                let normalized = self.normalize_result_for_profile(result).await;
                JsonRpcResponse::success(
                    id,
                    present_result(normalized, job.untrusted, &job.process_key),
                )
            }
            crate::jobs::JobState::Done(Err(e)) => present_error(
                id,
                e,
                serde_json::json!({ "server": job.server, "tool": job.tool }),
                &job.process_key,
            ),
        }
    }

    /// Serveurs de la config (nom, adresse) : ce qui est déjà connecté pour le catalogue.
    async fn configured_list(&self) -> Vec<(String, Option<String>)> {
        self.config
            .lock()
            .await
            .servers
            .iter()
            .map(|(name, cfg)| (name.clone(), cfg.url.clone()))
            .collect()
    }

    /// Outils internes du catalogue : `catalog_list`, `connect`, `ready`.
    async fn handle_catalog_tool(
        &self,
        id: Option<serde_json::Value>,
        tool: &str,
        arguments: serde_json::Value,
    ) -> JsonRpcResponse {
        let arg = |key: &str| {
            arguments
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(String::from)
        };
        let outcome = match tool {
            "catalog_list" => Ok(serde_json::json!({
                "services": crate::catalog::list_json(&self.configured_list().await),
                "next": "mcphub_call server=mcphub tool=connect arguments={\"name\": \"<service>\"} for a service not installed yet.",
            })),
            "connect" => match arg("name") {
                None => Err("name required (a service of catalog_list)".to_string()),
                Some(name) => {
                    let started = std::time::Instant::now();
                    let result = self.catalog_connect(&name, "agent").await;
                    self.record_audit(AuditEntry {
                        server: "mcphub".into(),
                        tool: format!("catalog/connect {}", name),
                        mode: "admin",
                        decision: "allow",
                        policy: "catalog".into(),
                        status: if result.is_ok() { "ok" } else { "error" },
                        duration_ms: Some(started.elapsed().as_millis() as u64),
                        error: result.as_ref().err().cloned(),
                        ..Default::default()
                    })
                    .await;
                    result
                }
            },
            _ => match arg("server") {
                None => Err("server required".to_string()),
                Some(server) => Ok(self.readiness(&server, arg("tool").as_deref()).await),
            },
        };
        let (payload, is_error) = match outcome {
            Ok(v) => (v, false),
            Err(e) => (serde_json::json!({ "error": e }), true),
        };
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&payload).unwrap_or_default() }],
                "isError": is_error,
            }),
        )
    }

    /// Connecte un service du catalogue pour le compte McpHub : recette ajoutée à la config si
    /// besoin, puis autorisation (OAuth en arrière-plan, code d'appareil GitHub, ou jeton à
    /// coller dans le tableau de bord). `by` : "agent" ou "dashboard". Le jeton ne passe jamais
    /// par la réponse.
    pub async fn catalog_connect(&self, name: &str, by: &str) -> Result<serde_json::Value, String> {
        let service = crate::catalog::find(name)
            .ok_or_else(|| format!("unknown service {} (see catalog_list)", name))?;
        let configured = self.configured_list().await;
        let server = match crate::catalog::installed_as(service, &configured) {
            Some(existing) => existing,
            None => {
                let entry = crate::catalog::config_entry(service);
                let path = crate::config::dedicated_config_path();
                let by_owned = by.to_string();
                let key = service.name.to_string();
                tokio::task::spawn_blocking(move || {
                    crate::config::update_raw_guarded(&path, None, |config| {
                        let servers_key = if config.get("servers").and_then(|v| v.as_object()).is_some() {
                            "servers"
                        } else {
                            "mcpServers"
                        };
                        if !config.get(servers_key).is_some_and(|v| v.is_object()) {
                            config[servers_key] = serde_json::json!({});
                        }
                        let servers = config[servers_key].as_object_mut().ok_or("config illisible")?;
                        if servers.keys().any(|k| k.eq_ignore_ascii_case(&key)) {
                            return Ok(((), false));
                        }
                        let mut entry = entry;
                        entry["addedBy"] = serde_json::json!({ "by": by_owned, "at": crate::audit::iso_utc_now() });
                        servers.insert(key.clone(), entry);
                        Ok(((), true))
                    })
                })
                .await
                .map_err(|e| e.to_string())??;
                self.reload_config_now().await;
                service.name.to_string()
            }
        };
        let base = serde_json::json!({ "ok": true, "server": server, "label": service.label });
        let with = |mut v: serde_json::Value, extra: serde_json::Value| {
            if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
                o.extend(e.clone());
            }
            v
        };
        let ready = |tools: usize| {
            serde_json::json!({
                "status": "ready",
                "tools": tools,
                "next": format!("Ready: mcphub_search server={}", server),
            })
        };
        match service.access {
            crate::catalog::Access::Open => {
                let tools = self.index_now(&server).await?;
                Ok(with(base, ready(tools.len())))
            }
            crate::catalog::Access::OAuth => {
                let srv = server.clone();
                let has_tokens = tokio::task::spawn_blocking(move || {
                    crate::oauth::load(&srv).and_then(|s| s.tokens).is_some()
                })
                .await
                .unwrap_or(false);
                if has_tokens {
                    let tools = self.index_now(&server).await?;
                    return Ok(with(base, ready(tools.len())));
                }
                let (manager, engine, srv, url) = (
                    self.child_manager.clone(),
                    self.search_engine.clone(),
                    server.clone(),
                    service.url.to_string(),
                );
                let started = match crate::oauth::start_login(&srv, &url, None).await {
                    Ok(started) => started,
                    // Rappelé pendant l'attente : la page déjà ouverte reste la bonne.
                    Err(e) if e.contains("deja en cours") => {
                        return Ok(with(
                            base,
                            serde_json::json!({
                                "status": "waiting_authorization",
                                "next": format!(
                                    "A {} sign-in is already waiting for the user in the browser (5 minutes from when it opened): ask the user to finish it. Then check again with mcphub_call server=mcphub tool=ready arguments={{\"server\": \"{}\"}}.",
                                    service.label, server
                                ),
                            }),
                        ))
                    }
                    Err(e) => return Err(format!("{} : connexion non lancee : {}", server, e)),
                };
                let auth_url = started.auth_url.clone();
                let opened_in = started.opened_in.clone();
                tokio::spawn(async move {
                    match started.done.await {
                        Ok(()) => {
                            manager.clear_start_failure(&srv).await;
                            if index_server(&manager, &engine, &srv).await.is_err() {
                                eprintln!("[McpHub][CATALOG] {}: authorized, indexing failed", srv);
                            }
                        }
                        Err(_) => {
                            eprintln!("[McpHub][CATALOG] {}: sign-in incomplete", srv)
                        }
                    }
                });
                Ok(with(
                    base,
                    serde_json::json!({
                        "status": "waiting_authorization",
                        "url": auth_url,
                        "openedIn": opened_in,
                        "next": format!(
                            "A {} sign-in tab is open in the background in {}: ask the user to go to it and click Authorize (5 minutes). If the user wants it in another browser or tab (another account), open \"url\" there instead, it is the same sign-in. Then check with mcphub_call server=mcphub tool=ready arguments={{\"server\": \"{}\"}}.",
                            service.label,
                            opened_in.as_deref().unwrap_or("the default browser"),
                            server
                        ),
                    }),
                ))
            }
            crate::catalog::Access::Token { var } => {
                let present = {
                    let v = var.to_string();
                    tokio::task::spawn_blocking(move || {
                        std::env::var(&v).is_ok() || crate::vault::list_names().contains(&v)
                    })
                    .await
                    .unwrap_or(false)
                };
                if present {
                    let tools = self.index_now(&server).await?;
                    return Ok(with(base, ready(tools.len())));
                }
                if by == "dashboard" {
                    return Ok(with(
                        base,
                        serde_json::json!({ "status": "needs_token", "var": var }),
                    ));
                }
                if let Some(client_id) =
                    crate::connectors::github_client_id().filter(|_| service.name == "github")
                {
                    let start = crate::connectors::github_device_start(&client_id).await?;
                    open_in_background(&start.verification_uri);
                    let reply = with(
                        base,
                        serde_json::json!({
                            "status": "waiting_device_code",
                            "user_code": start.user_code,
                            "verification_uri": start.verification_uri,
                            "next": "Give this code to the user: the GitHub page is open in a background tab, they paste the code and click Authorize. The token goes straight to the Keychain.",
                        }),
                    );
                    let (manager, engine, config, refresh, srv, v) = (
                        self.child_manager.clone(),
                        self.search_engine.clone(),
                        self.config.clone(),
                        self.catalog_refresh_in_progress.clone(),
                        server.clone(),
                        var.to_string(),
                    );
                    tokio::spawn(async move {
                        let token = match crate::connectors::github_device_wait(start).await {
                            Ok(t) => t,
                            Err(e) => {
                                eprintln!("[McpHub][CATALOG] {} : {}", srv, e);
                                return;
                            }
                        };
                        let (name, value) = (v.clone(), token.clone());
                        let stored = tokio::task::spawn_blocking(move || {
                            crate::vault::set(&name, &value)
                                .map(|_| std::env::set_var(&name, &value))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        if let Err(e) = stored {
                            eprintln!(
                                "[McpHub][CATALOG] {} : jeton non enregistre : {}",
                                srv,
                                e.replace(&token, "***")
                            );
                            return;
                        }
                        apply_config_change(engine.clone(), config, manager.clone(), refresh).await;
                        if let Err(e) = index_server(&manager, &engine, &srv).await {
                            eprintln!(
                                "[McpHub][CATALOG] {} connecte, outils pas encore lus : {}",
                                srv, e
                            );
                        }
                    });
                    return Ok(reply);
                }
                // Sans app GitHub : le tableau de bord s'ouvre sur la fenêtre « Colle ta clé ».
                let nonce =
                    crate::http_guard::create_login_nonce().ok_or("cannot open the dashboard")?;
                open_in_background(&format!(
                    "http://127.0.0.1:{}/login?nonce={}&next=connect:{}:{}",
                    crate::instance::port(),
                    nonce,
                    server,
                    var
                ));
                Ok(with(
                    base,
                    serde_json::json!({
                        "status": "needs_token",
                        "next": format!(
                            "A McpHub dashboard tab is open in the background on the {} connection window: ask the user to go to it, click Open pre-filled page, create the token and paste it there. The token never goes through this conversation.",
                            service.label
                        ),
                    }),
                ))
            }
        }
    }

    /// Démarre un serveur et range ses outils au catalogue partagé.
    async fn index_now(&self, server: &str) -> Result<Vec<ToolDef>, String> {
        index_server(&self.child_manager, &self.search_engine, server).await
    }

    /// Un outil est-il prêt ? Config, connexion, jetons, échéances, profil, quarantaine, dernière
    /// erreur : chaque problème avec sa solution.
    pub async fn readiness(&self, server: &str, tool: Option<&str>) -> serde_json::Value {
        let mut issues: Vec<serde_json::Value> = Vec::new();
        let mut issue = |problem: String, fix: String| {
            issues.push(serde_json::json!({ "problem": problem, "fix": fix }))
        };
        let connect_hint = |name: &str| {
            crate::catalog::find(name).map(|s| {
                format!(
                    "mcphub_call server=mcphub tool=connect arguments={{\"name\": \"{}\"}}",
                    s.name
                )
            })
        };
        let Some(name) = self.child_manager.resolve_name(server).await else {
            let fix = connect_hint(server).unwrap_or_else(|| {
                "mcphub_call server=mcphub tool=registry_search to find and install it".into()
            });
            issue(
                format!("{} is not configured (or is disabled)", server),
                fix,
            );
            return serde_json::json!({ "server": server, "ready": false, "issues": issues });
        };
        let (url, oauth) = {
            let config = self.config.lock().await;
            config
                .servers
                .get(&name)
                .map(|c| (c.url.clone(), c.oauth))
                .unwrap_or((None, false))
        };
        let task_name = name.clone();
        let (stored, alerts, raw) = tokio::task::spawn_blocking(move || {
            let stored: std::collections::BTreeSet<String> =
                crate::vault::list_names().into_iter().collect();
            let alerts: Vec<String> = crate::token_watch::alerts()
                .into_iter()
                .filter(|a| a.tenant.is_none() && a.meta.servers.iter().any(|s| s == &task_name))
                .map(|a| a.message())
                .collect();
            let raw = crate::tenant::configured_servers()
                .ok()
                .and_then(|m| m.get(&task_name).cloned());
            (stored, alerts, raw)
        })
        .await
        .unwrap_or_default();
        if url.is_some() && oauth && !stored.contains(&crate::oauth::vault_name(&name)) {
            issue(
                format!("{} is not signed in (OAuth)", name),
                connect_hint(&name).unwrap_or_else(|| {
                    format!(
                        "dashboard, Servers tab, card {}, button Connect (or `McpHub oauth login {}`)",
                        name, name
                    )
                }),
            );
        }
        if let Some(raw) = &raw {
            for var in crate::tenant::referenced_vars(raw) {
                if !stored.contains(&var) && std::env::var(&var).is_err() {
                    issue(
                        format!("{} is missing (used by {})", var, name),
                        format!("dashboard, Servers tab, card {}, button Connect", name),
                    );
                }
            }
        }
        for message in alerts {
            issue(
                message,
                format!("dashboard, Servers tab, card {}, button Replace", name),
            );
        }
        let profile = current_profile();
        match tool {
            Some(t) => {
                if let Some(reason) =
                    crate::toolguard::block_reason(&name, t, None, profile.as_deref())
                {
                    issue(
                        format!("{}/{} is blocked: {}", name, t, reason),
                        "review it in the dashboard or with `McpHub pins`".into(),
                    );
                }
            }
            None => {
                if !crate::toolguard::server_visible(&name, profile.as_deref()) {
                    issue(
                        format!("{} is hidden by this client's profile", name),
                        "change the profile in settings".into(),
                    );
                }
            }
        }
        if let Some(error) = crate::cache::load_cache().and_then(|c| c.errors.get(&name).cloned()) {
            issue(
                format!("last start failed: {}", error),
                "fix the cause above, then call again".into(),
            );
        }
        let running = self.child_manager.is_running(&name).await;
        let mut status = serde_json::json!({
            "server": name,
            "ready": issues.is_empty(),
            "running": running,
            "issues": issues,
        });
        // Un serveur que l'inactivité n'arrête pas : dire pourquoi (réglage, préchauffage, état gardé).
        if let Some(reason) = self.child_manager.kept_alive_reason(&name).await {
            status["keptAlive"] = serde_json::json!(reason);
        }
        status
    }

    /// Le client McpHub d'une conversation s'est déconnecté pour de bon : les serveurs locaux
    /// qu'elle a appelés l'apprennent.
    pub async fn conversation_closed(&self, session: &crate::child::CallSession) {
        self.navigation.close(&session.id);
        self.child_manager.session_closed(session).await;
    }

    async fn directory_read(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
        token: Option<&str>,
    ) -> JsonRpcResponse {
        use crate::credentialed_read as directory;
        let started = Instant::now();
        let tool = directory::TOOL;
        let run = async {
            if is_remote_call()
                || CODE_RUN.try_with(|_| ()).is_ok()
                || crate::child::call_session().is_none()
            {
                return Err(directory::DENIED);
            }
            let root = crate::child::call_root().ok_or(directory::DENIED)?;
            let aliases = directory::targets(&args)?;
            let binding = directory::binding(&root).ok_or(directory::DENIED)?;
            let digest = self
                .projects
                .check("mcphub", tool, &args, Some(&root))
                .map_err(|_| directory::DENIED)?
                .ok_or(directory::DENIED)?;
            if self
                .config
                .lock()
                .await
                .permissions
                .decide("mcphub", tool)
                .action
                != Action::Allow
            {
                return Err(directory::DENIED);
            }
            let item = serde_json::json!({"item_id":binding.item_id});
            let route = Route::Hub("localvault".to_owned());
            self.child_manager
                .check_vault_pin(&binding.executable_sha256)
                .await
                .map_err(|_| directory::UNAVAILABLE)?;
            let guard = self
                .policy_gate(&id, "discover", &route, "get_item", &item, token)
                .await
                .map_err(|_| directory::DENIED)?;
            if guard.project_digest != Some(digest) {
                return Err(directory::DENIED);
            }
            let reply = self
                .child_manager
                .private_vault_read(&binding.executable_sha256, item)
                .await
                .map_err(|_| directory::UNAVAILABLE)?;
            let secret = directory::header(reply, &binding)?;
            self.child_manager
                .check_vault_pin(&binding.executable_sha256)
                .await
                .map_err(|_| directory::UNAVAILABLE)?;
            if self
                .config
                .lock()
                .await
                .permissions
                .decide("localvault", "get_item")
                .action
                == Action::Deny
                || crate::toolguard::quarantined("localvault", "get_item").is_some()
            {
                return Err(directory::DENIED);
            }
            if directory::binding(&root).as_ref() != Some(&binding)
                || self.projects.check("mcphub", tool, &args, Some(&root)).ok()
                    != Some(Some(digest))
                || self
                    .config
                    .lock()
                    .await
                    .permissions
                    .decide("mcphub", tool)
                    .action
                    != Action::Allow
            {
                return Err(directory::DENIED);
            }
            directory::directory(&binding, &aliases, secret).await
        }
        .await;
        let (payload, status) = match run {
            Ok(data) => {
                let failed = data["targets"].as_array().is_none_or(|rows| {
                    rows.iter().any(|r| {
                        !matches!(r["status"].as_str(), Some("found" | "absent" | "pending"))
                    })
                });
                (data, if failed { "tool_error" } else { "ok" })
            }
            Err(why) => (
                serde_json::json!({"error":why}),
                if why == directory::DENIED {
                    "blocked"
                } else {
                    "tool_error"
                },
            ),
        };
        self.record_audit(AuditEntry {
            server: "mcphub".into(),
            tool: tool.into(),
            mode: "discover",
            policy: "directory.staging".into(),
            decision: if status == "blocked" { "deny" } else { "allow" },
            status,
            duration_ms: Some(started.elapsed().as_millis() as u64),
            ..Default::default()
        })
        .await;
        JsonRpcResponse::success(
            id,
            serde_json::json!({"content":[{"type":"text","text":payload.to_string()}],"isError":status!="ok"}),
        )
    }

    /// Outils internes de McpHub (`mcphub_call` avec `server: "mcphub"`) : bibliothèque du
    /// registre officiel. Une installation est appliquée tout de suite et ses outils indexés.
    async fn handle_hub_tool(
        &self,
        id: Option<serde_json::Value>,
        tool: &str,
        arguments: serde_json::Value,
        confirmation_token: Option<&str>,
    ) -> JsonRpcResponse {
        // Le profil du client s'applique aussi aux outils internes : un profil en lecture seule
        // ne désactive, n'ajoute ni n'installe aucun serveur.
        let mutating = crate::server_admin::is_write_tool(tool)
            || (crate::server_permissions::is_permission_tool(tool) && tool != "permissions_list")
            || crate::registry::is_install_tool(tool)
            || crate::catalog::is_catalog_write_tool(tool)
            || tool == "guardrail_set";
        if let Some(reason) =
            crate::toolguard::hub_block_reason(tool, mutating, current_profile().as_deref())
        {
            self.record_audit(AuditEntry {
                server: "mcphub".into(),
                tool: tool.to_string(),
                mode: "admin",
                decision: "deny",
                status: "blocked",
                policy: "toolguard".into(),
                arguments: Some(crate::audit::safe_arguments(&arguments)),
                ..Default::default()
            })
            .await;
            return JsonRpcResponse::error(
                id,
                -32001,
                format!("Bloque par McpHub : mcphub/{} : {}", tool, reason),
            );
        }
        if tool == crate::credentialed_read::TOOL {
            return self.directory_read(id, arguments, confirmation_token).await;
        }
        if crate::server_admin::is_admin_tool(tool) {
            return self
                .handle_admin_tool(id, tool, arguments, confirmation_token)
                .await;
        }
        if crate::server_permissions::is_permission_tool(tool) {
            return self.handle_permission_tool(id, tool, arguments).await;
        }
        if crate::guardrails::is_guardrail_tool(tool) {
            return self.handle_guardrail_tool(id, tool, arguments).await;
        }
        if crate::catalog::is_catalog_tool(tool) {
            return self.handle_catalog_tool(id, tool, arguments).await;
        }
        if mcp_hub::agents::skills::is_skill_tool(tool) {
            return self
                .handle_skill_tool(id, tool, arguments, confirmation_token)
                .await;
        }
        if crate::registry::is_install_tool(tool) {
            if let PolicyGate::Respond(response) = self
                .hub_tool_gate(&id, tool, &arguments, confirmation_token)
                .await
            {
                return response;
            }
        }
        let started = std::time::Instant::now();
        let mut outcome = crate::registry::agent_call(tool, &arguments).await;
        if let Ok(v) = &mut outcome {
            if v.get("ok").and_then(|o| o.as_bool()) == Some(true) {
                let name = v
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                self.reload_config_now().await;
                let tools = self.wait_for_tools(&name, 45).await;
                v["tools"] = serde_json::json!(tools);
                v["next"] = serde_json::json!(if tools.is_empty() {
                    format!("Installed. Its tools are still loading: mcphub_search with server={} in a few seconds.", name)
                } else {
                    format!("Ready: mcphub_call server={} tool=<one of tools>.", name)
                });
                if v.get("oauth").and_then(|o| o.as_bool()) == Some(true) && tools.is_empty() {
                    v["next"] = serde_json::json!(format!(
                        "Installed. This remote server signs in with OAuth: ask the user to run `McpHub oauth login {}` or click Sign in in the dashboard.",
                        name
                    ));
                }
            }
        }
        if crate::registry::is_install_tool(tool) {
            self.record_audit(AuditEntry {
                renamed_arguments: None,
                coerced_arguments: None,
                server: "mcphub".into(),
                tool: format!("registry/{}", tool),
                mode: "library",
                decision: if outcome.is_ok() { "allow" } else { "deny" },
                policy: "registry.agentInstall".into(),
                status: if outcome.is_ok() { "ok" } else { "error" },
                duration_ms: Some(started.elapsed().as_millis() as u64),
                arguments: Some(crate::audit::safe_arguments(&arguments)),
                error: outcome.as_ref().err().cloned(),
                tenant: None,
                agent: None,
                remote_client: None,
            })
            .await;
        }
        let (payload, is_error) = match outcome {
            Ok(v) => (v, false),
            Err(e) => (serde_json::json!({ "error": e }), true),
        };
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&payload).unwrap_or_default() }],
                "isError": is_error,
            }),
        )
    }

    /// Skills du dossier des agents pour un agent dont l'application ne les lit pas sur son
    /// disque (`skills_list`, `skill_read`). Lecture seule : autorisée sauf règle
    /// `server: "mcphub"`.
    async fn handle_skill_tool(
        &self,
        id: Option<serde_json::Value>,
        tool: &str,
        arguments: serde_json::Value,
        confirmation_token: Option<&str>,
    ) -> JsonRpcResponse {
        let text_result = |payload: serde_json::Value, is_error: bool| {
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&payload).unwrap_or_default() }],
                "isError": is_error,
            })
        };
        let default = crate::permissions::Decision {
            action: Action::Allow,
            source: "mcphub:skills".into(),
            reason: None,
        };
        let (decision, policy) = match self
            .hub_gate_with(&id, "skills", tool, &arguments, confirmation_token, default)
            .await
        {
            PolicyGate::Respond(response) => return response,
            PolicyGate::Proceed { decision, policy } => (decision, policy),
        };
        let started = std::time::Instant::now();
        let tool_owned = tool.to_string();
        let args = arguments.clone();
        let local_categories =
            !is_remote_call() && !CALL_TENANT.try_with(|t| t.is_some()).unwrap_or(false);
        // Un nom de skill qui n'existe pas : les noms proches sont proposés, aucun n'est lu à
        // sa place (comme pour un serveur mal tapé).
        let app = call_agent().unwrap_or_default();
        let folder = crate::child::call_root();
        let (outcome, close) = tokio::task::spawn_blocking(move || {
            use mcp_hub::agents::skills;
            let policy = match mcp_hub::agents::relay::Scope::current(&app, folder.as_deref()) {
                Ok(scope) => scope,
                Err(e) => return (Err(e), Vec::new()),
            };
            let Some(root) = mcp_hub::agents::layout::agents_dir() else {
                return (Err("Cannot find home directory".to_string()), Vec::new());
            };
            let found = skills::list_filtered(&root, |_, origin, _| policy.visible(origin));
            let outcome = if tool_owned == skills::LIST_TOOL && args.get("category").is_some() {
                if !local_categories {
                    Err("Dashboard categories are local to the hub owner.".to_string())
                } else {
                    crate::dashboard::category_index()
                        .and_then(|index| {
                            let id = index.lookup(args["category"].as_str()?)?.to_owned();
                            let filter = crate::categories::Filter { index, id };
                            let mut visible = filter.skills(&root);
                            visible.retain(|s| policy.visible(&s.origin));
                            Some(skills::list_reply(&visible))
                        })
                        .ok_or_else(|| "Unknown category. Search category:* for IDs.".to_string())
                }
            } else if tool_owned == skills::READ_TOOL && args["plugin_only"] == true {
                skills::plugin_instruction(&root, &found, &args)
            } else {
                skills::call_from(&found, &tool_owned, &args)
            };
            let asked = args
                .get("name")
                .and_then(|name| name.as_str())
                .map(str::trim);
            let close = match (&outcome, asked) {
                (Err(_), Some(asked)) if tool_owned == skills::READ_TOOL => {
                    if skills::find(&found, asked).is_err() {
                        close_skill_names(found.iter().map(|skill| skill.name.as_str()), asked)
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            };
            (outcome, close)
        })
        .await
        .unwrap_or_else(|e| (Err(format!("erreur interne : {}", e)), Vec::new()));
        self.record_audit(AuditEntry {
            renamed_arguments: None,
            coerced_arguments: None,
            server: "mcphub".into(),
            tool: format!("skills/{}", tool),
            mode: "skills",
            decision,
            policy,
            status: if outcome.is_ok() { "ok" } else { "error" },
            duration_ms: Some(started.elapsed().as_millis() as u64),
            arguments: Some(crate::audit::safe_arguments(&arguments)),
            error: outcome.as_ref().err().cloned(),
            tenant: None,
            agent: None,
            remote_client: None,
        })
        .await;
        let (payload, is_error) = match outcome {
            Ok(v) => (v, false),
            Err(e) if close.is_empty() => (serde_json::json!({ "error": e }), true),
            Err(e) => (
                serde_json::json!({
                    "error": format!("{} Did you mean '{}'? Nothing was read.", e, close.join("' or '")),
                    "did_you_mean": close,
                    "hint": format!("Call {} again with the exact name.", mcp_hub::agents::skills::READ_TOOL),
                }),
                true,
            ),
        };
        JsonRpcResponse::success(id, text_result(payload, is_error))
    }

    /// Guardrails of the route guard (`guardrails.rs`). Listing asks nothing; a change that
    /// makes a guardrail stronger is applied at once; one that makes any weaker applies only
    /// after the owner check of the operating system, and is refused where there is none.
    async fn handle_guardrail_tool(
        &self,
        id: Option<serde_json::Value>,
        tool: &str,
        arguments: serde_json::Value,
    ) -> JsonRpcResponse {
        let started = std::time::Instant::now();
        let config_path = crate::config::dedicated_config_path();
        let mut decision = "allow";
        let outcome: Result<serde_json::Value, String> = if tool == "guardrails_list" {
            crate::config::read_raw(&config_path).and_then(|config| {
                let mut view =
                    crate::guardrails::view(&config.unwrap_or_else(|| serde_json::json!({})))?;
                view["ownerCheck"] = serde_json::json!(crate::owner_check::available().is_ok());
                Ok(view)
            })
        } else {
            match self.guardrail_set(&arguments, &config_path).await {
                Ok((value, owner_checked)) => {
                    if owner_checked {
                        decision = "confirmed_owner";
                    }
                    Ok(value)
                }
                Err(e) => {
                    decision = "deny";
                    Err(e)
                }
            }
        };
        self.record_audit(AuditEntry {
            server: "mcphub".into(),
            tool: match (tool, crate::guardrails::parse_change(&arguments)) {
                ("guardrail_set", Ok(change)) => crate::guardrails::audit_action(&change),
                _ => format!("guardrails/{}", tool),
            },
            mode: "admin",
            decision,
            policy: "mcphub:guardrails".into(),
            status: if outcome.is_ok() { "ok" } else { "error" },
            duration_ms: Some(started.elapsed().as_millis() as u64),
            arguments: Some(crate::audit::safe_arguments(&arguments)),
            error: outcome.as_ref().err().cloned(),
            ..Default::default()
        })
        .await;
        let (payload, is_error) = match outcome {
            Ok(v) => (v, false),
            Err(e) => (serde_json::json!({ "error": e }), true),
        };
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&payload).unwrap_or_default() }],
                "isError": is_error,
            }),
        )
    }

    /// `server_disable` / `server_remove` of a server whose guardrails run: the owner confirms,
    /// or the call is refused. `Ok` when nothing would be weakened.
    async fn owner_check_for_server(
        &self,
        tool: &str,
        arguments: &serde_json::Value,
    ) -> Result<(), String> {
        let Some(name) = arguments.get("name").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        let before = crate::config::read_raw(&crate::config::dedicated_config_path())?
            .unwrap_or_else(|| serde_json::json!({}));
        let mut after = before.clone();
        let key = if after.get("servers").is_some() {
            "servers"
        } else {
            "mcpServers"
        };
        if let Some(servers) = after.get_mut(key).and_then(|v| v.as_object_mut()) {
            if tool == "server_remove" {
                servers.remove(name);
            } else if let Some(entry) = servers.get_mut(name) {
                entry["disabled"] = serde_json::json!(true);
            }
        }
        let weakened = crate::guardrails::weakened_between(&before, &after)?;
        if weakened.is_empty() {
            return Ok(());
        }
        if let Err(why) = crate::owner_check::available() {
            return Err(format!(
                "Refused: {} {} would stop McpHub guardrails, which needs the owner of this machine to confirm (Touch ID or the session password), and no owner check is available here ({}). Ask the user to do it in the McpHub dashboard.",
                tool, name, why
            ));
        }
        match verify_owner(crate::guardrails::owner_reason(&weakened, true), 120).await {
            crate::owner_check::OwnerAnswer::Verified => Ok(()),
            crate::owner_check::OwnerAnswer::Refused(why)
            | crate::owner_check::OwnerAnswer::Unavailable(why) => Err(format!(
                "Refused: the owner did not confirm ({}). Nothing changed. Do not ask again unless the user tells you to.",
                why
            )),
        }
    }

    /// `guardrail_set`: (result, whether the owner check ran).
    async fn guardrail_set(
        &self,
        arguments: &serde_json::Value,
        config_path: &std::path::Path,
    ) -> Result<(serde_json::Value, bool), String> {
        let change = crate::guardrails::parse_change(arguments)?;
        let (config, revision) = crate::config::read_raw_with_revision(config_path)?;
        let mut preview = config.unwrap_or_else(|| serde_json::json!({}));
        let applied = crate::guardrails::apply(&mut preview, &change)?;
        if !applied.changed {
            return Ok((serde_json::json!({ "ok": true, "unchanged": true }), false));
        }
        let owner_checked = !applied.weakened.is_empty();
        if owner_checked {
            if let Err(why) = crate::owner_check::available() {
                return Err(format!(
                    "Refused: weakening a guardrail needs the owner of this machine to confirm (Touch ID or the session password), and no owner check is available here ({}). Ask the user to change it in the McpHub dashboard, in the settings of the server the guardrail belongs to.",
                    why
                ));
            }
            let reason = crate::guardrails::owner_reason(&applied.weakened, true);
            match verify_owner(reason, 120).await {
                crate::owner_check::OwnerAnswer::Verified => {}
                crate::owner_check::OwnerAnswer::Refused(why)
                | crate::owner_check::OwnerAnswer::Unavailable(why) => {
                    return Err(format!(
                        "Refused: the owner did not confirm ({}). Nothing changed. Do not ask again unless the user tells you to.",
                        why
                    ))
                }
            }
        }
        // Written only if config.json is still the one the owner confirmed a change of.
        let path = config_path.to_path_buf();
        let written = tokio::task::spawn_blocking(move || {
            crate::config::update_raw_guarded(&path, Some(&revision), |config| {
                let applied = crate::guardrails::apply(config, &change)?;
                Ok((applied, true))
            })
        })
        .await
        .map_err(|e| format!("internal error: {}", e))??;
        Ok((
            serde_json::json!({
                "ok": true,
                "weakened": written.value.weakened,
                "next": "The route guard reads the new mode at the next call: nothing to restart.",
            }),
            owner_checked,
        ))
    }

    /// Permissions d'un serveur isolé (`server_permissions`). Une demande d'accord passe
    /// toujours par la fenêtre macOS, quels que soient les réglages : jamais de jeton, jamais
    /// de règle qui l'autoriserait d'office. Retirer ou lister ne demande rien.
    async fn handle_permission_tool(
        &self,
        id: Option<serde_json::Value>,
        tool: &str,
        arguments: serde_json::Value,
    ) -> JsonRpcResponse {
        let started = std::time::Instant::now();
        let config_path = crate::config::dedicated_config_path();
        let mut decision_label = "allow";
        let outcome: Result<serde_json::Value, String> = match tool {
            "permissions_list" => {
                let server = arguments
                    .get("server")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let path = config_path.clone();
                tokio::task::spawn_blocking(move || {
                    crate::server_permissions::list(&path, server.as_deref())
                })
                .await
                .unwrap_or_else(|e| Err(format!("erreur interne : {}", e)))
            }
            "permission_revoke" => {
                let path = config_path.clone();
                let args = arguments.clone();
                tokio::task::spawn_blocking(move || crate::server_permissions::revoke(&path, &args))
                    .await
                    .unwrap_or_else(|e| Err(format!("erreur interne : {}", e)))
            }
            _ => match self
                .permission_request(&id, tool, &arguments, &config_path)
                .await
            {
                Err(response) => return *response,
                Ok(result) => {
                    decision_label = "confirmed_human";
                    result
                }
            },
        };
        if outcome.as_ref().is_ok_and(|v| {
            tool != "permissions_list" && v.get("unchanged") != Some(&serde_json::json!(true))
        }) {
            // Le serveur dont la config a changé est relancé avec ses nouveaux droits.
            self.reload_config_now().await;
        }
        self.record_audit(AuditEntry {
            renamed_arguments: None,
            coerced_arguments: None,
            server: "mcphub".into(),
            tool: format!("permissions/{}", tool),
            mode: "admin",
            decision: decision_label,
            policy: "mcphub:permissions".into(),
            status: if outcome.is_ok() { "ok" } else { "error" },
            duration_ms: Some(started.elapsed().as_millis() as u64),
            arguments: Some(crate::audit::safe_arguments(&arguments)),
            error: outcome.as_ref().err().cloned(),
            tenant: None,
            agent: None,
            remote_client: None,
        })
        .await;
        let (payload, is_error) = match outcome {
            Ok(v) => (v, false),
            Err(e) => (serde_json::json!({ "error": e }), true),
        };
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&payload).unwrap_or_default() }],
                "isError": is_error,
            }),
        )
    }

    /// Demande validée, puis fenêtre de confirmation, puis écriture. `Err` : réponse déjà prête
    /// (refus de l'utilisateur, pas de fenêtre possible).
    async fn permission_request(
        &self,
        id: &Option<serde_json::Value>,
        tool: &str,
        arguments: &serde_json::Value,
        config_path: &std::path::Path,
    ) -> Result<Result<serde_json::Value, String>, Box<JsonRpcResponse>> {
        let Some(server) = arguments.get("server").and_then(|v| v.as_str()) else {
            return Ok(Err("server required".into()));
        };
        let listed = crate::server_permissions::list(config_path, Some(server));
        let known = listed
            .as_ref()
            .ok()
            .and_then(|v| v["servers"].as_array())
            .and_then(|rows| rows.first())
            .and_then(|row| row["server"].as_str())
            .map(String::from);
        let Some(server) = known else {
            return Ok(Err(listed.err().unwrap_or_else(|| {
                format!("no local server named {} (servers_list shows them)", server)
            })));
        };
        let grant = match crate::server_permissions::parse_grant(&server, arguments) {
            Ok(g) => g,
            Err(e) => return Ok(Err(e)),
        };
        let mut permissions = self.config.lock().await.permissions.clone();
        permissions.confirm_via_dialog = true;
        permissions.dialog_fallback_token = false;
        let decision = crate::permissions::Decision {
            action: Action::Confirm,
            source: "mcphub:permissions".into(),
            reason: Some(crate::server_permissions::describe(&server, &grant)),
        };
        let target = GateTarget {
            mode: "admin",
            server: "mcphub",
            instance: "mcphub",
            tool,
            arguments,
        };
        match self
            .permission_gate(id, target, None, &permissions, decision)
            .await
        {
            PolicyGate::Respond(response) => Err(Box::new(response)),
            PolicyGate::Proceed { .. } => {
                let path = config_path.to_path_buf();
                Ok(tokio::task::spawn_blocking(move || {
                    crate::server_permissions::grant(&path, &server, &grant)
                })
                .await
                .unwrap_or_else(|e| Err(format!("erreur interne : {}", e))))
            }
        }
    }

    /// Gestion des serveurs de config.json par l'agent (lister, ajouter, retirer, activer,
    /// désactiver) : confirmation selon l'outil, écriture protégée, rechargement, audit.
    async fn handle_admin_tool(
        &self,
        id: Option<serde_json::Value>,
        tool: &str,
        arguments: serde_json::Value,
        confirmation_token: Option<&str>,
    ) -> JsonRpcResponse {
        // Disabling or removing a server stops its guardrails: the owner check, as for
        // weakening them with guardrail_set.
        if matches!(tool, "server_disable" | "server_remove") {
            if let Err(reason) = self.owner_check_for_server(tool, &arguments).await {
                self.record_audit(AuditEntry {
                    server: "mcphub".into(),
                    tool: format!("admin/{}", tool),
                    mode: "admin",
                    decision: "deny",
                    status: "blocked",
                    policy: "mcphub:guardrails".into(),
                    arguments: Some(crate::audit::safe_arguments(&arguments)),
                    error: Some(reason.clone()),
                    ..Default::default()
                })
                .await;
                return JsonRpcResponse::error(id, -32001, reason);
            }
        }
        let default = match crate::server_admin::default_confirmation(tool) {
            Some(reason) => crate::permissions::Decision {
                action: Action::Confirm,
                source: "mcphub:servers".into(),
                reason: Some(reason.into()),
            },
            None => crate::permissions::Decision {
                action: Action::Allow,
                source: "mcphub:servers".into(),
                reason: None,
            },
        };
        let (decision, policy) = match self
            .hub_gate_with(&id, "admin", tool, &arguments, confirmation_token, default)
            .await
        {
            PolicyGate::Respond(response) => return response,
            PolicyGate::Proceed { decision, policy } => (decision, policy),
        };
        let started = std::time::Instant::now();
        let tenants = self.tenants.tenants();
        let tool_owned = tool.to_string();
        let args = arguments.clone();
        let mut outcome = tokio::task::spawn_blocking(move || {
            let tenants = tenants.as_ref().as_ref().map_err(|e| {
                format!("projects.json illisible, comptes clients inconnus : {}", e)
            })?;
            let config_path = crate::config::dedicated_config_path();
            let servers_dir = crate::registry::servers_dir();
            crate::server_admin::call(
                &tool_owned,
                &args,
                &crate::server_admin::Env {
                    config_path: &config_path,
                    servers_dir: &servers_dir,
                    tenants,
                },
            )
        })
        .await
        .unwrap_or_else(|e| Err(format!("erreur interne : {}", e)));
        if let Ok(v) = &mut outcome {
            let changed = crate::server_admin::is_write_tool(tool)
                && v.get("unchanged") != Some(&serde_json::json!(true));
            if changed {
                self.reload_config_now().await;
            }
            if tool == "server_add" {
                let name = v
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                let tools = if v.get("missingVariables").is_some() {
                    Vec::new()
                } else {
                    self.wait_for_tools(&name, 45).await
                };
                v["tools"] = serde_json::json!(tools);
                v["next"] = serde_json::json!(if !tools.is_empty() {
                    format!("Ready: mcphub_call server={} tool=<one of tools>.", name)
                } else if v.get("oauth").and_then(|o| o.as_bool()) == Some(true) {
                    format!("Added. This remote server signs in with OAuth: ask the user to run `McpHub oauth login {}` or click Sign in in the dashboard.", name)
                } else {
                    format!("Added. Tools not indexed yet: mcphub_search with server={} in a few seconds, or servers_list to see its error.", name)
                });
            }
        }
        self.record_audit(AuditEntry {
            renamed_arguments: None,
            coerced_arguments: None,
            server: "mcphub".into(),
            tool: format!("admin/{}", tool),
            mode: "admin",
            decision,
            policy,
            status: if outcome.is_ok() { "ok" } else { "error" },
            duration_ms: Some(started.elapsed().as_millis() as u64),
            arguments: Some(crate::audit::safe_arguments(&arguments)),
            error: outcome.as_ref().err().cloned(),
            tenant: None,
            agent: None,
            remote_client: None,
        })
        .await;
        let (payload, is_error) = match outcome {
            Ok(v) => (v, false),
            Err(e) => (serde_json::json!({ "error": e }), true),
        };
        JsonRpcResponse::success(
            id,
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&payload).unwrap_or_default() }],
                "isError": is_error,
            }),
        )
    }

    pub async fn reload_running_server(&self, name: &str) -> Result<serde_json::Value, String> {
        if !self.config.lock().await.servers.contains_key(name)
            || crate::child::is_root_instance(name)
            || crate::tenant::is_instance_name(name)
        {
            return Err("Unknown or unavailable server".into());
        }
        let count = self.child_manager.restart_server(name).await?;
        Ok(
            serde_json::json!({"state":if count.is_some(){"reloaded"}else{"pending"},"tools":count,"reason":self.child_manager.kept_alive_reason(name).await}),
        )
    }

    /// Relit la config tout de suite (au lieu d'attendre le surveillant, absent en mode stdio).
    pub async fn reload_config_now(&self) {
        apply_config_change(
            self.search_engine.clone(),
            self.config.clone(),
            self.child_manager.clone(),
            self.catalog_refresh_in_progress.clone(),
        )
        .await;
    }

    /// Outils d'un serveur dès qu'ils sont indexés (attente bornée).
    async fn wait_for_tools(&self, server: &str, max_secs: u64) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(max_secs);
        loop {
            {
                let engine = self.search_engine.lock().await;
                let names: Vec<String> = engine
                    .get_catalog()
                    .iter()
                    .filter(|e| e.server == server)
                    .map(|e| e.name.clone())
                    .collect();
                if !names.is_empty() {
                    return names;
                }
            }
            if let Some(cached) = crate::cache::load_cache() {
                if cached.errors.contains_key(server) {
                    return Vec::new();
                }
            }
            if std::time::Instant::now() >= deadline {
                return Vec::new();
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    /// Outil caché `crawl` : il appelle Cloudflare avec le jeton du démon (compte McpHub). Jamais
    /// depuis le dossier d'un tenant ; mêmes règles (`server: "mcphub"`, `tool: "crawl"`),
    /// profil et audit que les autres outils internes.
    async fn handle_crawl(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> JsonRpcResponse {
        let ctx = match self.call_context(&CallOrigin::from_args(&args)) {
            Ok(ctx) => ctx,
            Err(reason) => {
                return self
                    .refuse_for_tenant(id, None, "mcphub", "crawl", reason)
                    .await
            }
        };
        if let Context::Tenant(t) = &ctx {
            let reason = format!(
                "crawl utilise le compte Cloudflare de McpHub : refuse depuis le dossier du tenant {}",
                t.id
            );
            return self
                .refuse_for_tenant(id, Some(&ctx), "mcphub", "crawl", reason)
                .await;
        }
        if let Some(reason) =
            crate::toolguard::hub_block_reason("crawl", false, current_profile().as_deref())
        {
            return JsonRpcResponse::error(
                id,
                -32001,
                format!("Bloque par McpHub : mcphub/crawl : {}", reason),
            );
        }
        let token = args
            .get("confirmation_token")
            .and_then(|v| v.as_str())
            .map(String::from);
        let default = crate::permissions::Decision {
            action: Action::Allow,
            source: "mcphub:crawl".into(),
            reason: None,
        };
        let (decision, policy) = match self
            .hub_gate_with(&id, "crawl", "crawl", &args, token.as_deref(), default)
            .await
        {
            PolicyGate::Proceed { decision, policy } => (decision, policy),
            PolicyGate::Respond(response) => return response,
        };
        let started = Instant::now();
        let outcome = crawl::execute_crawl(args.clone()).await;
        self.record_audit(AuditEntry {
            renamed_arguments: None,
            coerced_arguments: None,
            server: "mcphub".into(),
            tool: "crawl".into(),
            mode: "crawl",
            decision,
            policy,
            status: if outcome.is_ok() { "ok" } else { "error" },
            duration_ms: Some(started.elapsed().as_millis() as u64),
            arguments: Some(crate::audit::safe_arguments(&args)),
            error: outcome.as_ref().err().cloned(),
            tenant: None,
            agent: None,
            remote_client: None,
        })
        .await;
        match outcome {
            Ok(content) => JsonRpcResponse::success(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": content
                    }]
                }),
            ),
            Err(e) => JsonRpcResponse::success(
                id,
                serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": format!("Crawl error: {}", e)
                    }],
                    "isError": true
                }),
            ),
        }
    }

    async fn handle_execute(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> JsonRpcResponse {
        let origin = CallOrigin::from_args(&args);
        let ctx = match self.call_context(&origin) {
            Ok(ctx) => ctx,
            Err(reason) => {
                let server = args.get("server").and_then(|v| v.as_str()).unwrap_or("?");
                let tool = args.get("tool").and_then(|v| v.as_str()).unwrap_or("?");
                return self.refuse_for_tenant(id, None, server, tool, reason).await;
            }
        };
        let tenant = ctx.tenant_id().map(String::from);
        let thread = crate::feedback::thread(&args);
        let trace = crate::call_trace::new(&origin, tenant.as_deref(), &args);
        let call = CALL_TENANT.scope(
            tenant,
            crate::call_trace::scope(trace, Box::pin(self.handle_execute_in(id, args, ctx))),
        );
        // Le dossier et la conversation suivent l'appel jusqu'au serveur ; un appel qui ne les donne
        // pas (code mode) garde ceux du `mcphub_run` qui l'a lancé.
        let root = session_root(&origin).or_else(crate::child::call_root);
        let session = origin.session.or_else(crate::child::call_session);
        let call = crate::feedback::THREAD.scope(thread, call);
        let call = crate::child::CALL_SESSION.scope(session, call);
        crate::child::CALL_ROOT.scope(root, call).await
    }

    async fn handle_execute_in(
        &self,
        id: Option<serde_json::Value>,
        mut args: serde_json::Value,
        ctx: Context,
    ) -> JsonRpcResponse {
        let named_tool = match args.get("tool").and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None => return JsonRpcResponse::error(id, -32602, "Missing 'tool' parameter".into()),
        };
        // `tool` may name its server (`supabase.execute_sql`, `MemoryPilot/recall`) when
        // `server` is left out.
        let (server, tool) = match args.get("server").and_then(|v| v.as_str()) {
            Some(s) => (s.to_string(), named_tool),
            None => match crate::signature::split_qualified(&named_tool) {
                Some((server, tool)) => (server.to_string(), tool.to_string()),
                None => {
                    return JsonRpcResponse::error(
                        id,
                        -32602,
                        "Missing 'server' parameter (or write tool as 'server.tool')".into(),
                    )
                }
            },
        };

        let arguments = args
            .get_mut("arguments")
            .map(serde_json::Value::take)
            .unwrap_or_else(|| serde_json::json!({}));
        // Résultat d'un appel long : relu par le compte qui l'a lancé, tenant compris.
        if server.eq_ignore_ascii_case("mcphub") && tool == "job_result" {
            return self
                .handle_job_result(id, &arguments, ctx.tenant_id())
                .await;
        }
        if server.eq_ignore_ascii_case("mcphub") {
            if tool == crate::credentialed_read::TOOL {
                let origin = CallOrigin::from_args(&args);
                let root = crate::child::call_root();
                if !crate::credentialed_read::same_workspace(origin.cwd.as_deref(), root.as_deref())
                {
                    self.record_audit(AuditEntry {
                        server,
                        tool,
                        mode: "discover",
                        policy: "directory.workspace".into(),
                        decision: "deny",
                        status: "blocked",
                        ..Default::default()
                    })
                    .await;
                    return JsonRpcResponse::error(
                        id,
                        -32001,
                        crate::credentialed_read::DENIED.to_owned(),
                    );
                }
            }
            // Outils internes (bibliothèque, installation dans la config McpHub) : pas depuis le
            // dossier d'un tenant, sauf "mcphub" dans ses sharedServers.
            if let Context::Tenant(t) = &ctx {
                // Lister aussi : la liste nomme les serveurs et les comptes clients qui les utilisent.
                // Catalogue et diagnostic aussi : ils décrivent les serveurs et jetons de McpHub.
                if tool == crate::credentialed_read::TOOL
                    || crate::server_admin::is_admin_tool(&tool)
                    || crate::server_permissions::is_permission_tool(&tool)
                    || crate::guardrails::is_guardrail_tool(&tool)
                    || crate::catalog::is_catalog_tool(&tool)
                {
                    let reason = format!(
                        "gerer les serveurs McpHub est toujours refuse depuis le dossier du tenant {}",
                        t.id
                    );
                    return self
                        .refuse_for_tenant(id, Some(&ctx), &server, &tool, reason)
                        .await;
                }
                if !t.shared_servers.contains("mcphub") {
                    let reason = format!(
                        "outils internes McpHub refuses dans le dossier du tenant {} (ajouter \"mcphub\" a ses sharedServers pour les permettre)",
                        t.id
                    );
                    return self
                        .refuse_for_tenant(id, Some(&ctx), &server, &tool, reason)
                        .await;
                }
            }
            let token = args.get("confirmation_token").and_then(|v| v.as_str());
            return self.handle_hub_tool(id, &tool, arguments, token).await;
        }
        // Nom mal tapé (`supabaze`) : jamais exécuté sous un autre nom (les règles du projet ont
        // été vérifiées sur le nom reçu) ; le serveur proche est seulement suggéré.
        let resolved = self.child_manager.resolve_name(&server).await;
        if resolved.is_none() {
            // Seulement un serveur que ce contexte peut utiliser : un compte client ne doit
            // pas découvrir par approximation un serveur qui ne lui est pas ouvert.
            let open = self.tenants.open_servers();
            if let Some(close) = self
                .child_manager
                .closest_name(&server)
                .await
                .filter(|close| {
                    crate::tenant::route(&ctx, close, &open).is_ok()
                        && crate::toolguard::server_visible(close, current_profile().as_deref())
                })
            {
                return JsonRpcResponse::error_with_data(
                    id,
                    -32602,
                    format!(
                        "Unknown server '{}' (serveur inconnu) : vouliez-vous dire '{}' ? Rien n'a ete execute.",
                        server, close
                    ),
                    serde_json::json!({
                        "server": server,
                        "tool": tool,
                        "did_you_mean": close,
                        "hint": "Rappeler avec le nom exact du serveur."
                    }),
                );
            }
        }
        // Cloisonnement des tenants : décidé avant tout le reste, sur le nom canonique.
        let canonical = resolved.unwrap_or_else(|| server.clone());
        let route = match self.route_call(&ctx, &canonical).await {
            Ok(route) => route,
            Err(reason) => {
                return self
                    .refuse_for_tenant(id, Some(&ctx), &server, &tool, reason)
                    .await
            }
        };
        let bypass_cache = args
            .get("bypass_cache")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let indexed_server_name = {
            let config = self.config.lock().await;
            if config.servers.contains_key(&canonical) {
                canonical.clone()
            } else {
                config
                    .servers
                    .keys()
                    .find(|name| server_matches_filter(name, &server))
                    .cloned()
                    .unwrap_or_else(|| server.clone())
            }
        };
        let (tool, execute_strategy, tool_schema, tool_untrusted, read_only_hint) = {
            let engine = self.search_engine.lock().await;
            if engine.has_server(&indexed_server_name) {
                if let Some(indexed_tool) = engine.find_tool(&indexed_server_name, &tool) {
                    let schema = indexed_tool.tool_def.input_schema.clone();
                    let untrusted = indexed_tool.untrusted_output;
                    (
                        tool,
                        ExecuteRouteStrategy::ExactCatalogMatch,
                        Some(schema),
                        untrusted,
                        indexed_tool.tool_def.read_only_hint(),
                    )
                } else if let Some(indexed_tool) =
                    engine.find_tool_case_insensitive(&indexed_server_name, &tool)
                {
                    let schema = indexed_tool.tool_def.input_schema.clone();
                    let untrusted = indexed_tool.untrusted_output;
                    (
                        indexed_tool.original_name.clone(),
                        ExecuteRouteStrategy::CaseInsensitiveCatalogMatch,
                        Some(schema),
                        untrusted,
                        indexed_tool.tool_def.read_only_hint(),
                    )
                } else if let Some(indexed_tool) =
                    single_same_name(&engine, &indexed_server_name, &tool)
                {
                    // The asked name written with other dashes or underscores: the same tool,
                    // like a different case. Checked again below under its real name.
                    let schema = indexed_tool.tool_def.input_schema.clone();
                    let untrusted = indexed_tool.untrusted_output;
                    (
                        indexed_tool.original_name.clone(),
                        ExecuteRouteStrategy::CaseInsensitiveCatalogMatch,
                        Some(schema),
                        untrusted,
                        indexed_tool.tool_def.read_only_hint(),
                    )
                } else {
                    if let Some(reason) = crate::toolguard::block_reason(
                        &indexed_server_name,
                        &tool,
                        None,
                        current_profile().as_deref(),
                    ) {
                        return JsonRpcResponse::error(
                            id,
                            -32001,
                            format!(
                                "Bloque par McpHub : {}/{} : {}",
                                indexed_server_name, tool, reason
                            ),
                        );
                    }
                    self.record_execute_route(ExecuteRouteStrategy::UnknownToolError)
                        .await;
                    // Close names are only suggested, with their signature: never called in place
                    // of the asked one. None close: a sample of the server's tools.
                    let profile = current_profile();
                    let on_server: Vec<&crate::search::IndexedTool> = engine
                        .tools_on_server(&indexed_server_name)
                        .into_iter()
                        .filter(|t| {
                            crate::toolguard::block_reason(
                                &t.server_name,
                                &t.original_name,
                                Some(&t.tool_def),
                                profile.as_deref(),
                            )
                            .is_none()
                        })
                        .collect();
                    let close = crate::signature::close_names(
                        &tool,
                        on_server.iter().map(|t| t.original_name.as_str()),
                    );
                    let mut data = serde_json::json!({
                        "server": indexed_server_name,
                        "requested_tool": tool,
                    });
                    let message = if close.is_empty() {
                        data["available_tools_sample"] = serde_json::json!(on_server
                            .iter()
                            .take(10)
                            .map(|t| t.original_name.clone())
                            .collect::<Vec<_>>());
                        data["hint"] =
                            serde_json::json!("Use mcphub_search to find the correct tool name.");
                        format!(
                            "Unknown tool '{}' on server '{}'",
                            tool, indexed_server_name
                        )
                    } else {
                        let candidates: Vec<String> = close
                            .iter()
                            .take(CLOSE_TOOL_NAMES)
                            .filter_map(|name| on_server.iter().find(|t| t.original_name == *name))
                            .map(|t| {
                                crate::signature::qualified(
                                    &t.server_name,
                                    &t.original_name,
                                    &t.tool_def.input_schema,
                                )
                            })
                            .collect();
                        data["did_you_mean"] = serde_json::json!(candidates);
                        format!(
                            "Unknown tool '{}' on server '{}': nothing was executed. Did you mean: {}?",
                            tool,
                            indexed_server_name,
                            candidates.join(" | ")
                        )
                    };
                    return JsonRpcResponse::error_with_data(id, -32602, message, data);
                }
            } else {
                // Uncatalogued tool: assume untrusted by default to be safe (e.g. a freshly
                // added MCP server we haven't indexed yet).
                let assume_untrusted = untrusted::is_untrusted(&tool, "");
                (
                    tool,
                    ExecuteRouteStrategy::UncataloguedBypass,
                    None,
                    assume_untrusted,
                    None,
                )
            }
        };

        // Un argument absent du schéma serait ignoré en silence par beaucoup de serveurs, et
        // l'outil partirait sur ses valeurs par défaut (`path` au lieu de `project` : audit de
        // tous les projets au lieu d'un seul). Refusé ici, avant toute confirmation ou exécution,
        // sauf sur un outil en lecture seule où chaque nom inconnu n'a qu'un candidat possible :
        // l'argument est alors renommé et l'agent en est averti.
        let mut arguments = arguments;
        let mut renamed: Vec<(String, String)> = Vec::new();
        let mut tool_schema = tool_schema;
        let mut read_only_hint = read_only_hint;
        if let Some(schema) = tool_schema.as_mut() {
            let mut unknown = unknown_arguments(schema, &arguments);
            // Serveur mis à jour sans changement de config : le catalogue garde son ancien schéma
            // et refuserait un argument que la nouvelle version accepte. Ses outils sont relus
            // une fois (au plus une fois par minute et par serveur) avant de répondre.
            if !unknown.is_empty() {
                if let Some(fresh) = self.relist_tool(route.key(), &tool).await {
                    read_only_hint = fresh.read_only_hint();
                    *schema = fresh.input_schema;
                    unknown = unknown_arguments(schema, &arguments);
                }
            }
            if !unknown.is_empty() {
                let accepted = accepted_arguments(schema);
                let candidates: Vec<(String, Vec<String>)> = unknown
                    .iter()
                    .map(|name| (name.clone(), closest_argument(name, &accepted)))
                    .collect();
                if let Some(renames) = safe_renames(
                    &candidates,
                    &arguments,
                    read_only_hint,
                    &pinned_argument_keys(&args),
                ) {
                    rename_arguments(&mut arguments, &renames);
                    renamed = renames;
                } else {
                    let guesses: Vec<String> = candidates
                        .iter()
                        .filter(|(_, guesses)| !guesses.is_empty())
                        .map(|(name, guesses)| format!("{} for '{}'", or_list(guesses), name))
                        .collect();
                    let message = format!(
                        "Unknown argument{} {} for {}/{}: nothing was executed. Accepted arguments: {}.{}",
                        if unknown.len() > 1 { "s" } else { "" },
                        unknown
                            .iter()
                            .map(|name| format!("'{}'", name))
                            .collect::<Vec<_>>()
                            .join(", "),
                        indexed_server_name,
                        tool,
                        accepted.join(", "),
                        if guesses.is_empty() {
                            String::new()
                        } else {
                            format!(" Did you mean {}?", guesses.join(", "))
                        },
                    );
                    self.record_audit(AuditEntry {
                        server: indexed_server_name.clone(),
                        tool: tool.clone(),
                        mode: "discover",
                        decision: "deny",
                        policy: "schema".into(),
                        status: "blocked",
                        duration_ms: Some(0),
                        arguments: Some(crate::audit::safe_arguments(&arguments)),
                        error: Some(message.clone()),
                        ..Default::default()
                    })
                    .await;
                    return JsonRpcResponse::error_with_data(
                        id,
                        -32602,
                        message,
                        serde_json::json!({
                            "server": indexed_server_name,
                            "tool": tool,
                            "unknown_arguments": unknown,
                            "signature": crate::signature::qualified(&indexed_server_name, &tool, schema),
                        }),
                    );
                }
            }
        }
        let rename_note = (!renamed.is_empty()).then(|| rename_note(&renamed));
        // Safe type fixes only (`"15000"` → 15000, `"true"` → true, one value → a list of one),
        // before any permission, confirmation or audit: they all see the arguments sent.
        let coerced = match &tool_schema {
            Some(schema) => crate::signature::coerce(schema, &mut arguments),
            None => Vec::new(),
        };
        let coerce_note = (!coerced.is_empty()).then(|| crate::signature::coerce_note(&coerced));

        // Permissions : appliquées avant le cache, pour qu'un outil bloqué le reste même en cache.
        let confirmation_token = args
            .get("confirmation_token")
            .and_then(|v| v.as_str())
            .map(String::from);
        // Le contrôle et l'appel portent sur le même nom canonique, celui que le
        // gestionnaire de processus utilisera réellement (pas de contournement par la casse,
        // les tirets ou les underscores).
        let server = canonical;
        let policy_started = Instant::now();
        let AuthorizedTool {
            decision: gate_decision,
            policy: gate_policy,
            live,
            project_digest,
        } = match self
            .policy_gate(
                &id,
                "discover",
                &route,
                &tool,
                &arguments,
                confirmation_token.as_deref(),
            )
            .await
        {
            Ok(authorized) => authorized,
            Err(response) => return *response,
        };
        crate::call_trace::elapsed(crate::call_trace::Phase::Policy, policy_started);
        let audit_base = AuditEntry {
            server: server.clone(),
            tool: tool.clone(),
            mode: "discover",
            decision: gate_decision,
            policy: gate_policy,
            arguments: Some(arguments.clone()),
            renamed_arguments: (!renamed.is_empty()).then(|| {
                renamed
                    .iter()
                    .map(|(from, to)| format!("{}->{}", from, to))
                    .collect()
            }),
            coerced_arguments: (!coerced.is_empty())
                .then(|| coerced.iter().map(|c| c.argument.clone()).collect()),
            ..Default::default()
        };

        // Cache hit short-circuit: only for the tools listed in settings.responseCache.tools,
        // only when caller didn't bypass. Ni readOnlyHint: true ni le nom n'y admettent un outil.
        let process_key = route.key().to_string();
        let read_only_hint = if live.declared_destructive() || read_only_hint == Some(false) {
            Some(false)
        } else {
            live.read_only_hint().or(read_only_hint)
        };
        // Use the same enrollment snapshot for cache admission and dispatch.
        // Sessions still revalidate against disk when handling a question.
        let courly_handoff = server == "rocketwright"
            && tool == "fl_mail_code"
            && arguments.get("courlyAccount").is_some();
        let private_login = courly_handoff || courly_login::PRIVATE_READ.try_with(|_| ()).is_ok();
        // Keep both sides of the approved sign-in out of interactive forms.
        let form_policy = if private_login {
            None
        } else {
            crate::forms::templates(&server, &tool)
        };
        let interactive = form_policy.is_some()
            || server.eq_ignore_ascii_case("rocketwright")
            || server.eq_ignore_ascii_case("localvault");
        let in_script = script::in_script();
        let (cache_ttl, opted_in, mutating, media_profile, defer_after, script_read) = {
            let config = self.config.lock().await;
            let settings = &config.response_cache;
            self.response_cache.set_ttl_secs(settings.ttl_secs);
            (
                if interactive {
                    None
                } else {
                    settings.cache_ttl(&server, &tool, read_only_hint)
                },
                settings.shares_stateless_reads(&server, &tool),
                !settings.is_read(&server, &tool, read_only_hint),
                config.media_profile.as_str(),
                config.defer_after_secs,
                in_script && !interactive && !controls_computer(&server, &config.controls_computer),
            )
        };
        // The user-approved mailbox response must never be cached, coalesced or retained as a deferred result.
        let (cache_ttl, defer_after) = if private_login {
            (None, 0)
        } else {
            (cache_ttl, defer_after)
        };
        // A catalog entry alone cannot authorize overlapping script calls.
        // Confirm live permissions, the tool declaration and the instance state.
        if script_read
            && gate_decision == "allow"
            && confirmation_token.is_none()
            && !mutating
            && !private_login
            && shared_reads::safe_read(&tool, &live)
            && self
                .child_manager
                .allows_script_reads(&process_key, &live)
                .await
        {
            script::admit_read().await;
        } else if in_script {
            script::barrier().await;
        }
        let scoped_args = cache_ttl.map(|_| {
            let mut scoped = shared_reads::scoped_args(&audit_base, &arguments, media_profile);
            scoped["project"] = serde_json::json!(project_digest);
            scoped
        });
        // `bypass_cache` saute la lecture du cache, pas son rangement : la réponse fraîche
        // remplace l'ancienne, sinon l'appel suivant resservirait celle d'avant.
        let cache_read_ttl = cache_ttl.filter(|_| !bypass_cache);
        let epoch = self.child_manager.epoch();
        // Cache, processus et métriques : par instance (`serveur@tenant`), jamais partagés
        // entre McpHub et un tenant.
        // Relevée avant l'appel : une écriture concurrente la fait avancer.
        let cache_generation = if cache_ttl.is_some() && bypass_cache {
            self.response_cache.begin_refresh(&process_key)
        } else {
            self.response_cache.generation(&process_key)
        };
        if let (Some(ttl), Some(scoped)) = (cache_read_ttl, &scoped_args) {
            if let Some(hit) =
                self.response_cache
                    .get_within(&process_key, &tool, scoped, epoch, ttl)
            {
                let mut value = hit.value;
                if let Some(obj) = value.as_object_mut() {
                    obj.insert(
                        "_cache".into(),
                        serde_json::json!({
                            "hit": true,
                            "age_ms": hit.age_ms,
                        }),
                    );
                    if tool_untrusted {
                        obj.insert(
                            "_untrusted".into(),
                            serde_json::json!({
                                "is_external_data": true,
                                "hint": untrusted::UNTRUSTED_HINT,
                            }),
                        );
                    }
                }
                // Compté à part : un hit ne passe pas par le serveur et ne fausse pas p50 / p95.
                self.metrics
                    .lock()
                    .await
                    .tools
                    .entry(format!("{}__{}", process_key, tool))
                    .or_default()
                    .record_cache_hit();
                self.record_execute_route(execute_strategy).await;
                self.record_audit(AuditEntry {
                    status: "cache_hit",
                    duration_ms: Some(0),
                    ..audit_base.clone()
                })
                .await;
                return JsonRpcResponse::success(
                    id,
                    with_argument_notes(value, rename_note.as_deref(), coerce_note.as_deref()),
                );
            }
        }

        // Short circuit-breaker: if this server recently returned a quota/rate-limit error,
        // fail fast (0 ms) with an alternative connected server instead of burning round trips.
        if !bypass_cache {
            if let Some((remaining, kind, reason)) = self.active_cooldown(&process_key) {
                let alt = self
                    .find_alternative_server(&indexed_server_name, &tool, &ctx)
                    .await;
                let alt_hint = match &alt {
                    Some((alt_srv, alt_tool)) => format!(
                        " Alternative connected server for this task: {}/{} (mcphub_call server=\"{}\", tool=\"{}\").",
                        alt_srv, alt_tool, alt_srv, alt_tool
                    ),
                    None => String::new(),
                };
                let message = format!(
                    "Server '{}' is temporarily paused ({}s remaining) because it is {}: {}.{} Pass bypass_cache: true to retry immediately.",
                    server,
                    remaining,
                    kind.label(),
                    reason,
                    alt_hint
                );
                self.record_audit(AuditEntry {
                    policy: "cooldown".into(),
                    status: "error",
                    duration_ms: Some(0),
                    error: Some(message.clone()),
                    ..audit_base.clone()
                })
                .await;
                let mut data = serde_json::json!({
                    "server": server,
                    "tool": tool,
                    "cooldown_remaining_secs": remaining,
                    "reason": kind.label(),
                });
                if let Some((alt_srv, alt_tool)) = alt {
                    data["alternative"] = serde_json::json!({
                        "server": alt_srv,
                        "tool": alt_tool,
                    });
                }
                return JsonRpcResponse::error_with_data(id, -32004, message, data);
            }
        }

        // A cache hit needs no in-flight reader. The stricter checks for
        // sharing a live exchange never disable an explicitly configured cache.
        let shareable = cache_read_ttl.is_some()
            && opted_in
            && gate_decision == "allow"
            && confirmation_token.is_none()
            && shared_reads::safe_read(&tool, &live)
            && self.stateless_instance(&server, &process_key).await;
        let shared_read = scoped_args.as_ref().filter(|_| shareable).map(|scoped| {
            shared_reads::ReadKey::new(&process_key, &tool, scoped, epoch, cache_generation)
        });
        // The confirmation belongs to this single local call. Never put it in
        // tool arguments, a cache key, or the audit record.
        let login = if courly_handoff {
            match self.approve_courly_login(&arguments, &ctx).await {
                Ok(login) => Some(login),
                Err(message) => return JsonRpcResponse::error(id, -32001, message.into()),
            }
        } else {
            None
        };
        let delivery = self
            .execute_authorized(
                &process_key,
                arguments.clone(),
                audit_base,
                mutating,
                shared_read,
                Presentation::Discover {
                    form_policy,
                    login,
                    untrusted: tool_untrusted,
                    defer_after,
                    project_digest,
                },
            )
            .await;
        self.record_execute_route(execute_strategy).await;
        let res = match delivery {
            ToolReply::Complete(res) => res,
            ToolReply::Deferred(reply) => {
                return JsonRpcResponse::success(
                    id,
                    with_argument_notes(
                        serde_json::json!({ "content": [{ "type": "text", "text": reply.to_string() }] }),
                        rename_note.as_deref(),
                        coerce_note.as_deref(),
                    ),
                )
            }
        };

        match res {
            Ok(result) => {
                let mut normalized = self.normalize_result_for_profile(result).await;
                if let Some(recall) = self.local_recall.get() {
                    if !is_remote_call()
                        && matches!(ctx, Context::Hub)
                        && crate::child::call_root().is_none()
                        && crate::native_client::server::completed(&normalized)
                    {
                        recall.remember(&indexed_server_name, &tool);
                    }
                }
                if let Some(err_text) = extract_tool_error_text(&normalized) {
                    if let Some(kind) = classify_cooldown_error(&err_text) {
                        self.record_cooldown(&process_key, kind, &err_text);
                        let alt = self
                            .find_alternative_server(&indexed_server_name, &tool, &ctx)
                            .await;
                        let note = match alt {
                            Some((alt_srv, alt_tool)) => format!(
                                "[McpHub] Server '{}' paused for {}s ({}). Try connected alternative: {}/{} instead.",
                                server,
                                kind.duration().as_secs(),
                                kind.label(),
                                alt_srv,
                                alt_tool
                            ),
                            None => format!(
                                "[McpHub] Server '{}' paused for {}s ({}).",
                                server,
                                kind.duration().as_secs(),
                                kind.label()
                            ),
                        };
                        if let Some(content) =
                            normalized.get_mut("content").and_then(|c| c.as_array_mut())
                        {
                            content.push(serde_json::json!({ "type": "text", "text": note }));
                        }
                    }
                } else {
                    self.clear_cooldown(&process_key);
                }
                if let (Some(ttl), Some(scoped)) = (cache_ttl, &scoped_args) {
                    self.response_cache.put_if_current(
                        &process_key,
                        &tool,
                        scoped,
                        &normalized,
                        epoch,
                        crate::response_cache::Admission {
                            generation: cache_generation,
                            ttl,
                        },
                    );
                }
                // Après le cache : la note dépend de l'instant (demande faite ou déjà faite).
                if let Some(err_text) = extract_tool_error_text(&normalized) {
                    if let Some(note) = self.permission_note(&process_key, &err_text).await {
                        if let Some(content) =
                            normalized.get_mut("content").and_then(|c| c.as_array_mut())
                        {
                            content.push(serde_json::json!({ "type": "text", "text": note }));
                        }
                    }
                }
                let normalized = present_result(normalized, tool_untrusted, &process_key);
                JsonRpcResponse::success(
                    id,
                    with_argument_notes(normalized, rename_note.as_deref(), coerce_note.as_deref()),
                )
            }
            Err(mut e) => {
                let mut data = serde_json::json!({
                    "server": server,
                    "tool": tool,
                    "args_received": arguments,
                });
                if let Some(kind) = classify_cooldown_error(&e) {
                    self.record_cooldown(&process_key, kind, &e);
                    let alt = self
                        .find_alternative_server(&indexed_server_name, &tool, &ctx)
                        .await;
                    let note = match &alt {
                        Some((alt_srv, alt_tool)) => format!(
                            "[McpHub] Server '{}' paused for {}s ({}). Try connected alternative: {}/{} instead.",
                            server,
                            kind.duration().as_secs(),
                            kind.label(),
                            alt_srv,
                            alt_tool
                        ),
                        None => format!(
                            "[McpHub] Server '{}' paused for {}s ({}).",
                            server,
                            kind.duration().as_secs(),
                            kind.label()
                        ),
                    };
                    e = format!("{}\n\n{}", e, note);
                    data["cooldown_secs"] = serde_json::json!(kind.duration().as_secs());
                    if let Some((alt_srv, alt_tool)) = alt {
                        data["alternative"] = serde_json::json!({
                            "server": alt_srv,
                            "tool": alt_tool,
                        });
                    }
                }
                if let Some(note) = self.permission_note(&process_key, &e).await {
                    e = format!("{}\n\n{}", e, note);
                    data["permission_request"] = serde_json::json!(note);
                }
                if let Some(note) = &rename_note {
                    e = format!("{}\n\n{}", e, note);
                    data["arguments_renamed"] = serde_json::json!(note);
                }
                if let Some(note) = &coerce_note {
                    e = format!("{}\n\n{}", e, note);
                    data["arguments_coerced"] = serde_json::json!(note);
                }
                if failure_status(&e) == "error" {
                    if let Some(schema) = tool_schema {
                        data["signature"] = serde_json::json!(crate::signature::qualified(
                            &indexed_server_name,
                            &tool,
                            &schema
                        ));
                        data["hint"] = serde_json::json!(
                            "The tool returned an error. Check `signature` (`?` = optional); mcphub_search with expand=true gives the full schema."
                        );
                    }
                }
                present_error(id, e, data, &process_key)
            }
        }
    }

    /// Relit les outils d'un serveur démarré après un argument inconnu, et rend la définition
    /// fraîche de `tool`. Même chemin qu'une annonce `tools/list_changed` : épinglage et
    /// quarantaine (toolguard) revoient la liste relue, puis le catalogue et l'index sont mis à
    /// jour ; un outil dont la définition a changé reste soumis au contrôle avant l'appel.
    /// `None` : serveur arrêté, relu il y a moins d'une minute, ou relecture impossible.
    async fn relist_tool(&self, process_key: &str, tool: &str) -> Option<ToolDef> {
        if !self.child_manager.is_running(process_key).await {
            return None;
        }
        let allowed = {
            let mut relists = self
                .schema_relists
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            take_relist_turn(&mut relists, process_key, Instant::now())
        };
        if !allowed {
            return None;
        }
        let tools = match self.child_manager.refresh_tools(process_key).await? {
            Ok(tools) => tools,
            Err(e) => {
                eprintln!(
                    "[McpHub][WARN] {} : relecture des outils impossible : {}",
                    process_key, e
                );
                return None;
            }
        };
        let fresh = tools.iter().find(|t| t.name == tool).cloned();
        if let Some(mut cache) = crate::cache::load_cache() {
            if apply_refreshed_tools(&mut cache, process_key, tools) {
                self.search_engine
                    .lock()
                    .await
                    .build_index(indexed_tools_from_servers(&cache.servers));
                crate::cache::save_cache_state(&cache);
            }
        }
        fresh
    }

    async fn handle_passthrough_call(
        &self,
        id: Option<serde_json::Value>,
        prefixed_name: &str,
        arguments: serde_json::Value,
    ) -> JsonRpcResponse {
        // Parse "server__tool" format
        let parts = self.split_prefixed(prefixed_name).await;
        if parts.len() != 2 {
            return JsonRpcResponse::error(
                id,
                -32602,
                format!("Invalid tool name format: {}", prefixed_name),
            );
        }

        let canonical_server = self
            .child_manager
            .resolve_name(parts[0])
            .await
            .unwrap_or_else(|| parts[0].to_string());
        let server = canonical_server.as_str();
        let tool = parts[1];
        // Le passthrough n'a pas de dossier de travail : comptes McpHub uniquement, jamais
        // une instance de tenant.
        let route = match crate::tenant::route(&Context::Hub, server, &Default::default()) {
            Ok(route) => route,
            Err(reason) => return self.refuse_for_tenant(id, None, server, tool, reason).await,
        };

        // En mode passthrough, le jeton de confirmation voyage dans un argument réservé,
        // retiré avant l'envoi au serveur.
        let mut arguments = arguments;
        let confirmation_token = arguments
            .as_object_mut()
            .and_then(|obj| obj.remove("_mcphub_confirmation_token"))
            .and_then(|v| v.as_str().map(String::from));
        let AuthorizedTool {
            decision: gate_decision,
            policy: gate_policy,
            live,
            ..
        } = match self
            .policy_gate(
                &id,
                "passthrough",
                &route,
                tool,
                &arguments,
                confirmation_token.as_deref(),
            )
            .await
        {
            Ok(authorized) => authorized,
            Err(response) => return *response,
        };
        let base = AuditEntry {
            server: server.to_string(),
            tool: tool.to_string(),
            mode: "passthrough",
            decision: gate_decision,
            policy: gate_policy,
            arguments: Some(arguments.clone()),
            ..Default::default()
        };
        let res = match self
            .execute_authorized(
                server,
                arguments,
                base,
                live.declared_destructive()
                    || live.read_only_hint() == Some(false)
                    || !ResponseCache::is_cacheable(tool),
                None,
                Presentation::Passthrough,
            )
            .await
        {
            ToolReply::Complete(res) => res,
            ToolReply::Deferred(reply) => return JsonRpcResponse::success(id, reply),
        };

        match res {
            Ok(result) => {
                let normalized = self.normalize_result_for_profile(result).await;
                JsonRpcResponse::success(id, normalized)
            }
            Err(e) => {
                tool_failure_response(id, e, serde_json::json!({ "server": server, "tool": tool }))
            }
        }
    }

    /// `serveur__reste` découpé sur le plus long nom de serveur configuré qui le préfixe : un nom
    /// de serveur peut lui-même contenir `__`. Sinon, premier `__`.
    async fn split_prefixed<'a>(&self, prefixed: &'a str) -> Vec<&'a str> {
        let names = self.configured_server_names().await;
        split_on_server(prefixed, &names)
    }

    /// `prompts/get` et `resources/read` : mêmes contrôles de serveur qu'un appel d'outil.
    /// Jamais une instance (`serveur@tenant`, `serveur#dossier`) désignée par son nom ; nom
    /// canonique ; profil ; serveur interdit par les permissions ; garde des outils fermée.
    async fn read_method_gate(
        &self,
        id: &Option<serde_json::Value>,
        raw: &str,
        method: &'static str,
        arguments: &serde_json::Value,
    ) -> Result<String, Box<JsonRpcResponse>> {
        if let Err(reason) = crate::tenant::route(&Context::Hub, raw, &Default::default()) {
            return Err(Box::new(
                self.refuse_for_tenant(id.clone(), None, raw, method, reason)
                    .await,
            ));
        }
        let Some(canonical) = self.child_manager.resolve_name(raw).await else {
            return Err(Box::new(JsonRpcResponse::error(
                id.clone(),
                -32602,
                format!("Unknown server: {}", raw),
            )));
        };
        if !crate::toolguard::server_visible(&canonical, current_profile().as_deref()) {
            return Err(Box::new(JsonRpcResponse::error(
                id.clone(),
                -32001,
                format!("Serveur {} hors du profil McpHub", canonical),
            )));
        }
        self.check_project_access(id, "passthrough", &canonical, method, arguments)
            .await?;
        let permissions = self.config.lock().await.permissions.clone();
        let blocked = if permissions.denies_server(&canonical) {
            Some("serveur interdit par la politique McpHub".to_string())
        } else {
            crate::toolguard::guard_closed_reason()
        };
        if let Some(reason) = blocked {
            self.record_audit(AuditEntry {
                server: canonical.clone(),
                tool: method.to_string(),
                mode: "passthrough",
                decision: "deny",
                status: "blocked",
                policy: "permissions".into(),
                ..Default::default()
            })
            .await;
            return Err(Box::new(JsonRpcResponse::error(
                id.clone(),
                -32001,
                format!(
                    "Bloque par McpHub : {} ({}) : {}",
                    canonical, method, reason
                ),
            )));
        }
        Ok(canonical)
    }

    async fn audit_read_method(
        &self,
        server: &str,
        method: &'static str,
        started: Instant,
        outcome: &Result<serde_json::Value, String>,
    ) {
        self.record_audit(AuditEntry {
            server: server.to_string(),
            tool: method.to_string(),
            mode: "passthrough",
            decision: "allow",
            policy: "permissions".into(),
            status: audit_status(outcome),
            duration_ms: Some(started.elapsed().as_millis() as u64),
            error: audit_error(outcome),
            ..Default::default()
        })
        .await;
    }

    /// Le serveur, s'il relaie ses skills (`serveSkills`) et passe la politique McpHub, sous son
    /// nom canonique ; sinon la raison du refus.
    async fn skill_server_gate(
        &self,
        server: &str,
        method: &'static str,
        arguments: &serde_json::Value,
    ) -> Result<String, String> {
        let canonical = self
            .read_method_gate(&None, server, method, arguments)
            .await
            .map_err(|response| {
                response
                    .error
                    .map(|error| error.message)
                    .unwrap_or_else(|| format!("{} refused", method))
            })?;
        if !self
            .child_manager
            .skill_servers()
            .await
            .contains(&canonical)
        {
            return Err(format!(
                "{} does not relay its skills (\"serveSkills\": true in its config.json entry)",
                canonical
            ));
        }
        Ok(canonical)
    }

    /// Les skills des serveurs qui les relaient (`serveSkills`), par serveur, telles que leur
    /// `skills/list` les décrit (adresse, front matter, fichiers avec empreinte et taille). Un
    /// serveur qui ne déclare pas l'extension, refusé ou en panne, va dans `errors`.
    pub async fn relayed_skills(&self) -> serde_json::Value {
        // Un serveur qui pagine sans fin n'est pas lu au-delà.
        const PAGE_LIMIT: usize = 20;
        let mut servers = Vec::new();
        let mut errors = Vec::new();
        for server in self.child_manager.skill_servers().await {
            let canonical = match self
                .skill_server_gate(&server, "skills/list", &serde_json::Value::Null)
                .await
            {
                Ok(canonical) => canonical,
                Err(error) => {
                    errors.push(serde_json::json!({ "server": server, "error": error }));
                    continue;
                }
            };
            match self.child_manager.offers_skills(&canonical).await {
                Ok(true) => {}
                Ok(false) => {
                    errors.push(serde_json::json!({
                        "server": canonical,
                        "error": format!("does not declare the {} extension", crate::child::SKILLS_EXTENSION),
                    }));
                    continue;
                }
                Err(error) => {
                    errors.push(serde_json::json!({ "server": canonical, "error": error }));
                    continue;
                }
            }
            let started = Instant::now();
            let mut skills = Vec::new();
            let mut cursor: Option<String> = None;
            let mut outcome: Result<serde_json::Value, String> = Ok(serde_json::json!({}));
            for _ in 0..PAGE_LIMIT {
                let params = match &cursor {
                    Some(cursor) => serde_json::json!({ "cursor": cursor }),
                    None => serde_json::json!({}),
                };
                outcome = self
                    .child_manager
                    .call_method(&canonical, "skills/list", params)
                    .await;
                let Ok(page) = &outcome else { break };
                if let Some(listed) = page.get("skills").and_then(|v| v.as_array()) {
                    skills.extend(listed.iter().cloned());
                }
                cursor = page
                    .get("nextCursor")
                    .and_then(|v| v.as_str())
                    .filter(|c| !c.is_empty())
                    .map(String::from);
                if cursor.is_none() {
                    break;
                }
            }
            self.audit_read_method(&canonical, "skills/list", started, &outcome)
                .await;
            match outcome {
                Ok(_) => servers.push(serde_json::json!({ "server": canonical, "skills": skills })),
                Err(error) => {
                    errors.push(serde_json::json!({ "server": canonical, "error": error }))
                }
            }
        }
        serde_json::json!({ "servers": servers, "errors": errors })
    }

    /// Un fichier d'une skill relayée, tel que le `resources/read` du serveur le rend.
    pub async fn read_relayed_skill_file(
        &self,
        server: &str,
        uri: &str,
    ) -> Result<serde_json::Value, String> {
        let arguments = serde_json::json!({ "uri": uri });
        let canonical = self
            .skill_server_gate(server, "resources/read", &arguments)
            .await?;
        let started = Instant::now();
        let outcome = self
            .child_manager
            .call_method(&canonical, "resources/read", arguments)
            .await;
        self.audit_read_method(&canonical, "resources/read", started, &outcome)
            .await;
        outcome
    }

    async fn handle_prompts_list(&self, id: Option<serde_json::Value>) -> JsonRpcResponse {
        JsonRpcResponse::success(id, serde_json::json!({ "prompts": [] }))
    }

    async fn handle_prompts_get(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> JsonRpcResponse {
        let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let parts = self.split_prefixed(name).await;
        if parts.len() != 2 {
            return JsonRpcResponse::error(id, -32602, "Invalid prompt name format".into());
        }
        let mut new_args = args.clone();
        new_args["name"] = serde_json::json!(parts[1]);
        let canonical = match self
            .read_method_gate(&id, parts[0], "prompts/get", &new_args)
            .await
        {
            Ok(canonical) => canonical,
            Err(response) => return *response,
        };
        let server = canonical.as_str();

        let started = Instant::now();
        let outcome = self
            .child_manager
            .call_method(server, "prompts/get", new_args)
            .await;
        self.audit_read_method(server, "prompts/get", started, &outcome)
            .await;
        match outcome {
            Ok(res) => {
                let normalized = self.normalize_result_for_profile(res).await;
                JsonRpcResponse::success(id, normalized)
            }
            Err(e) => JsonRpcResponse::error(id, -32000, e),
        }
    }

    async fn handle_resources_list(&self, id: Option<serde_json::Value>) -> JsonRpcResponse {
        JsonRpcResponse::success(id, serde_json::json!({ "resources": [] }))
    }

    async fn handle_resource_templates_list(
        &self,
        id: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        JsonRpcResponse::success(id, serde_json::json!({ "resourceTemplates": [] }))
    }

    async fn handle_resources_read(
        &self,
        id: Option<serde_json::Value>,
        args: serde_json::Value,
    ) -> JsonRpcResponse {
        let uri = args.get("uri").and_then(|v| v.as_str()).unwrap_or("");
        let parts = self.split_prefixed(uri).await;
        if parts.len() != 2 {
            return JsonRpcResponse::error(id, -32602, "Invalid resource uri format".into());
        }
        let mut new_args = args.clone();
        new_args["uri"] = serde_json::json!(parts[1]);
        let canonical = match self
            .read_method_gate(&id, parts[0], "resources/read", &new_args)
            .await
        {
            Ok(canonical) => canonical,
            Err(response) => return *response,
        };
        let server = canonical.as_str();

        let started = Instant::now();
        let outcome = self
            .child_manager
            .call_method(server, "resources/read", new_args)
            .await;
        self.audit_read_method(server, "resources/read", started, &outcome)
            .await;
        match outcome {
            Ok(res) => {
                let normalized = self.normalize_result_for_profile(res).await;
                JsonRpcResponse::success(id, normalized)
            }
            Err(e) => JsonRpcResponse::error(id, -32000, e),
        }
    }

    /// L'identifiant reçu est celui du client, pas celui que McpHub a donné au serveur enfant :
    /// le transmettre tel quel pouvait annuler l'appel d'un autre client. Sans table de
    /// correspondance, l'annulation n'est pas relayée (l'appel se termine ou expire).
    async fn handle_cancel(&self, args: serde_json::Value) {
        eprintln!(
            "[McpHub][INFO] notifications/cancelled recu (requestId {}) : non relaye aux serveurs",
            args.get("requestId").cloned().unwrap_or_default()
        );
    }
}

/// Statut d'audit : "error" si l'appel a échoué, "tool_error" si le serveur a répondu
/// avec `isError: true`, sinon "ok".
fn audit_status(res: &Result<serde_json::Value, String>) -> &'static str {
    match res {
        Err(e) => failure_status(e),
        Ok(v) if v.get("isError").and_then(|b| b.as_bool()).unwrap_or(false) => "tool_error",
        Ok(_) => "ok",
    }
}

/// Résultat présenté à l'agent : marque des données externes (contre l'injection de consignes)
/// et avis de jeton expiré ou bientôt expiré. Hors cache : appliqué à chaque réponse.
fn present_result(
    mut normalized: serde_json::Value,
    untrusted: bool,
    process_key: &str,
) -> serde_json::Value {
    if untrusted {
        if let Some(obj) = normalized.as_object_mut() {
            obj.insert(
                "_untrusted".into(),
                serde_json::json!({
                    "is_external_data": true,
                    "hint": untrusted::UNTRUSTED_HINT,
                }),
            );
        }
    }
    let failed = normalized.get("isError").and_then(|v| v.as_bool()) == Some(true);
    if let Some(note) = crate::token_watch::note_for(process_key, failed) {
        if let Some(obj) = normalized.as_object_mut() {
            if let Some(content) = obj.get_mut("content").and_then(|c| c.as_array_mut()) {
                content.push(serde_json::json!({ "type": "text", "text": note }));
            }
            obj.insert("_token_alert".into(), serde_json::json!(note));
        }
    }
    normalized
}

/// Erreur présentée à l'agent, avec l'avis de jeton expiré en fin de message (le statut se lit
/// en tête).
fn present_error(
    id: Option<serde_json::Value>,
    mut e: String,
    mut data: serde_json::Value,
    process_key: &str,
) -> JsonRpcResponse {
    if let Some(note) = crate::token_watch::note_for(process_key, true) {
        if !e.contains(&note) {
            e = format!("{}\n\n{}", e, note);
        }
        data["token_alert"] = serde_json::json!(note);
    }
    tool_failure_response(id, e, data)
}

/// Résultat d'un appel lancé dans sa propre tâche : une tâche interrompue (panique, arrêt du
/// démon) laisse une issue inconnue, jamais rejouée.
fn joined_result(
    joined: Result<Result<serde_json::Value, String>, tokio::task::JoinError>,
    server: &str,
    tool: &str,
) -> Result<serde_json::Value, String> {
    joined.unwrap_or_else(|e| {
        Err(format!(
            "{} {}/{} : appel interrompu dans McpHub ({}) ; verifier s'il a eu lieu avant de relancer",
            crate::child::UNKNOWN_OUTCOME,
            server,
            tool,
            e
        ))
    })
}

/// Message d'erreur noté au journal : l'erreur McpHub, ou le texte d'une erreur rendue par
/// l'outil (`isError`), sans secret et borné. Sans lui, impossible de savoir pourquoi un outil
/// échoue.
fn audit_error(res: &Result<serde_json::Value, String>) -> Option<String> {
    let text = match res {
        Err(e) => e.clone(),
        Ok(v) if v.get("isError").and_then(|b| b.as_bool()).unwrap_or(false) => v
            .get("content")
            .and_then(|c| c.as_array())
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "erreur rendue sans texte".into()),
        Ok(_) => return None,
    };
    let text = crate::redaction::redact_text(&text);
    Some(crate::util::truncate_chars(&text, 500, " [tronque]"))
}

/// État réel d'un appel en échec : rien n'a été exécuté, effet inconnu, ou erreur rendue.
fn failure_status(e: &str) -> &'static str {
    if e.starts_with(crate::budget::DENY) {
        return "blocked";
    }
    if crate::child::is_unknown_outcome(e) {
        "unknown_outcome"
    } else if crate::child::is_not_sent(e) {
        "not_executed"
    } else {
        "error"
    }
}

/// Erreur JSON-RPC d'un appel d'outil, avec l'état réel dans `data.status`.
fn tool_failure_response(
    id: Option<serde_json::Value>,
    e: String,
    mut data: serde_json::Value,
) -> JsonRpcResponse {
    let status = failure_status(&e);
    data["status"] = serde_json::json!(status);
    match status {
        "unknown_outcome" => {
            data["hint"] = serde_json::json!(
                "Ne pas relancer automatiquement : verifier d'abord si l'action a eu lieu."
            );
        }
        "not_executed" => {
            data["hint"] = serde_json::json!("Rien n'a ete execute : relancer est sans risque.");
        }
        _ => {}
    }
    JsonRpcResponse::error_with_data(id, -32000, e, data)
}

/// Découpe `serveur__reste` sur le plus long nom de `servers` suivi de `__`, sinon sur le
/// premier `__`. Deux morceaux, ou un seul si aucun séparateur.
fn split_on_server<'a>(prefixed: &'a str, servers: &[String]) -> Vec<&'a str> {
    let known = servers
        .iter()
        .filter(|name| {
            prefixed.len() > name.len() + 2
                && prefixed.starts_with(name.as_str())
                && prefixed[name.len()..].starts_with("__")
        })
        .max_by_key(|name| name.len());
    match known {
        Some(name) => vec![&prefixed[..name.len()], &prefixed[name.len() + 2..]],
        None => prefixed.splitn(2, "__").collect(),
    }
}

fn server_matches_filter(server_name: &str, filter: &str) -> bool {
    let normalized_server_name = normalize_server_key(server_name);
    let normalized_filter = normalize_server_key(filter);
    normalized_server_name == normalized_filter || server_name.eq_ignore_ascii_case(filter)
}

pub(crate) fn normalize_server_key(value: &str) -> String {
    value.to_lowercase().replace(['-', '_', ' '], "")
}

fn resolve_server_name(server_name: &str, candidates: &[String]) -> Option<String> {
    candidates
        .iter()
        .find(|candidate| server_matches_filter(candidate, server_name))
        .cloned()
}

/// Longueur, en lettres et chiffres, sous laquelle un nom de serveur ne se lit pas dans une
/// demande : un nom d'une ou deux lettres (`x`, `db`) y passe pour un mot ordinaire
/// (« X-Frame-Options », « 5.x »). L'argument `server` le désigne. Même seuil pour un mot de
/// la demande qui n'écrit qu'un morceau d'un mot du nom (`named_until`).
const NAMED_SERVER_MIN_CHARS: usize = 3;

/// Les mots d'une demande, en minuscules : suites de lettres et de chiffres.
fn request_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// Les mots d'un nom de serveur : ceux d'une demande, coupés aussi là où une majuscule suit
/// une minuscule et entre lettres et chiffres (`MemoryPilot` : memory, pilot ; `ms365` : ms,
/// 365).
fn server_name_words(name: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(name.len() + 8);
    let mut previous: Option<char> = None;
    for c in name.chars() {
        if let Some(before) = previous {
            let case_changes = before.is_lowercase() && c.is_uppercase();
            let kind_changes = (before.is_alphabetic() && c.is_numeric())
                || (before.is_numeric() && c.is_alphabetic());
            if case_changes || kind_changes {
                spaced.push(' ');
            }
        }
        spaced.push(c);
        previous = Some(c);
    }
    request_words(&spaced)
}

/// Le dernier des mots de `words` qui, à partir de `start`, écrivent `name` en entier. Chaque
/// mot de la demande écrit un ou plusieurs mots entiers du nom (« app store connect »,
/// « appstore connect », « appstoreconnect »), ou bien plusieurs mots de la demande, d'au moins
/// `NAMED_SERVER_MIN_CHARS` caractères chacun, écrivent ensemble un seul mot du nom (« phone
/// simulator » pour `phonesimulator`). Un mot de la demande à cheval sur deux mots du nom ne
/// compte pas : ni « legitimate » pour `git`, ni « apps to reconnect » pour `app-store-connect`.
/// Un mot plus court n'écrit pas un morceau de nom : ni « to do » pour `todo`, ni « up date »
/// pour `update`.
fn named_until(words: &[String], start: usize, name: &[String]) -> Option<usize> {
    let mut word_index = start;
    let mut named = 0;
    while named < name.len() {
        let word = words.get(word_index)?;
        let part = &name[named];
        if word.len() >= part.len() {
            // Ce mot de la demande écrit ce mot du nom, et les suivants s'ils y sont collés.
            let mut rest = word.as_str();
            while !rest.is_empty() {
                rest = rest.strip_prefix(name.get(named)?.as_str())?;
                named += 1;
            }
            word_index += 1;
        } else {
            // Ce mot du nom est écrit en plusieurs mots de la demande.
            let mut rest = part.as_str();
            while !rest.is_empty() {
                let piece = words.get(word_index)?;
                if piece.chars().count() < NAMED_SERVER_MIN_CHARS {
                    return None;
                }
                rest = rest.strip_prefix(piece.as_str())?;
                word_index += 1;
            }
            named += 1;
        }
    }
    word_index.checked_sub(1).filter(|last| *last >= start)
}

/// Les suites de mots de `words` qui écrivent `name` : (premier mot, dernier mot).
fn name_spans(words: &[String], name: &[String]) -> Vec<(usize, usize)> {
    (0..words.len())
        .filter_map(|start| named_until(words, start, name).map(|last| (start, last)))
        .collect()
}

/// Le serveur que la demande nomme, s'il n'y en a qu'un. Un nom se lit par mots entiers : les
/// mots du nom, dans l'ordre, séparés ou collés (`app-store-connect` est nommé par « app store
/// connect » comme par « appstoreconnect », `phonesimulator` par « phone simulator »). Jamais
/// par un morceau de mot : « legitimate » ne nomme pas un serveur `git`, ni « SvelteKit » un
/// serveur `svelte`, sinon la recherche se limiterait à ce serveur pour une demande qui ne le
/// vise pas. Un nom écrit à l'intérieur d'un nom plus long ne compte pas : « git hub » nomme
/// `git-hub`, pas `git`.
fn infer_server_filter(query: &str, server_names: &[String]) -> Option<String> {
    let words = request_words(query);
    let named: Vec<(&String, Vec<(usize, usize)>)> = server_names
        .iter()
        .filter_map(|server_name| {
            let name = server_name_words(server_name);
            let chars: usize = name.iter().map(|word| word.chars().count()).sum();
            if chars < NAMED_SERVER_MIN_CHARS {
                return None;
            }
            let spans = name_spans(&words, &name);
            (!spans.is_empty()).then_some((server_name, spans))
        })
        .collect();
    let inside_another = |server: usize, span: &(usize, usize)| {
        named.iter().enumerate().any(|(other, (_, spans))| {
            other != server
                && spans
                    .iter()
                    .any(|outer| outer != span && outer.0 <= span.0 && span.1 <= outer.1)
        })
    };
    let mut standing = named
        .iter()
        .enumerate()
        .filter(|(server, (_, spans))| spans.iter().any(|span| !inside_another(*server, span)))
        .map(|(_, (server_name, _))| *server_name);

    match (standing.next(), standing.next()) {
        (Some(server_name), None) => Some(server_name.clone()),
        _ => None,
    }
}

const SEARCH_HINT_COMPACT: &str =
    "Call mcphub_call directly (? optional). For schemas use expand=true.";
const SEARCH_HINT_SERVERS: &str =
    "Other tools in servers: mcphub_search query=<tool> server=<server> expand=true.";
const SEARCH_HINT_SERVERS_ONLY: &str = "No tool match. Pick a tool in servers, then mcphub_search query=<tool> server=<server> expand=true.";

/// Place, en caractères, des noms d'outils d'un serveur décrit avec une recherche.
const SERVER_TOOL_NAMES_CHARS: usize = 900;

/// Le nombre d'outils indexés des serveurs `servers` que `findable` laisse passer.
fn findable_tool_count(
    engine: &SearchEngine,
    servers: &[String],
    findable: &dyn Fn(&IndexedTool) -> bool,
) -> usize {
    servers
        .iter()
        .map(|server| {
            engine
                .tools_on_server(server)
                .into_iter()
                .filter(|tool| findable(tool))
                .count()
        })
        .sum()
}

/// Ce que `mcphub_search` dit des serveurs qui répondent à la demande, deux au plus : celui
/// dont l'`intent` (ce à quoi il sert, d'après la config) répond le mieux, et celui que la
/// recherche vise (`aimed` : son filtre, sinon le serveur du premier outil rendu). Chacun avec
/// son `intent` et le nom de ses outils, pour qu'un outil que ni son nom ni sa description ne
/// font remonter reste trouvable sans seconde recherche à l'aveugle. `intents` : les serveurs
/// visibles qui déclarent un `intent` ; `usable` : les outils que le profil laisse passer.
fn search_server_entries(
    engine: &SearchEngine,
    query: &str,
    aimed: Option<&str>,
    intents: &[(String, String)],
    usable: &dyn Fn(&IndexedTool) -> bool,
) -> Vec<serde_json::Value> {
    let mut servers: Vec<&str> = crate::search::rank_documents(intents, query, 1)
        .first()
        .map(|(_, best)| intents[*best].0.as_str())
        .into_iter()
        .collect();
    if let Some(aimed) = aimed.filter(|aimed| !servers.contains(aimed)) {
        servers.push(aimed);
    }
    servers
        .into_iter()
        .filter_map(|server| {
            let intent = intents
                .iter()
                .find(|(name, _)| name == server)
                .map(|(_, intent)| intent.as_str());
            let mut names: Vec<&str> = engine
                .tools_on_server(server)
                .into_iter()
                .filter(|tool| usable(tool))
                .map(|tool| tool.original_name.as_str())
                .collect();
            if names.is_empty() && intent.is_none() {
                return None;
            }
            names.sort_unstable();
            let mut entry = serde_json::json!({ "server": server });
            if let Some(intent) = intent {
                entry["intent"] = serde_json::json!(intent);
            }
            // Guillemets et virgule compris, comme la liste est écrite dans la réponse.
            let size = |name: &str| name.chars().count() + 3;
            if names.iter().map(|name| size(name)).sum::<usize>() <= SERVER_TOOL_NAMES_CHARS {
                if !names.is_empty() {
                    entry["all_tools"] = serde_json::json!(names);
                }
                return Some(entry);
            }
            // Trop de noms pour la place : ceux qui répondent à la demande d'abord, par score,
            // puis les autres par ordre alphabétique, et le nombre de ceux qui manquent.
            let only: HashSet<String> = HashSet::from([server.to_string()]);
            let mut ordered: Vec<&str> = if query.trim().is_empty() {
                Vec::new()
            } else {
                engine
                    .search_scored(query, Some(&only), &HashMap::new())
                    .into_iter()
                    .filter(|(_, tool)| usable(tool))
                    .map(|(_, tool)| tool.original_name.as_str())
                    .collect()
            };
            let ranked: HashSet<&str> = ordered.iter().copied().collect();
            ordered.extend(names.iter().copied().filter(|name| !ranked.contains(name)));
            let mut room = SERVER_TOOL_NAMES_CHARS;
            let shown: Vec<&str> = ordered
                .into_iter()
                .take_while(|name| {
                    let fits = size(name) <= room;
                    if fits {
                        room -= size(name);
                    }
                    fits
                })
                .collect();
            entry["more_tools"] = serde_json::json!(names.len() - shown.len());
            entry["tools"] = serde_json::json!(shown);
            Some(entry)
        })
        .collect()
}

/// Coupe un texte à `limit` caractères au plus, sur la dernière limite de mot : un mot n'est
/// jamais coupé en deux, sauf un mot unique plus long que la limite.
/// Un résultat de `mcphub_search` : un outil indexé, ou l'entrée d'un skill qui répond à la
/// demande.
enum SearchHit<'a> {
    Tool(&'a IndexedTool),
    Skill(serde_json::Value),
}

/// Range les skills trouvés parmi les outils classés, chacun devant le premier outil au score
/// plus faible : la pagination les compte comme les autres résultats.
fn merge_skill_hits(
    tools: Vec<(f64, &IndexedTool)>,
    skills: Vec<(f64, serde_json::Value)>,
) -> Vec<SearchHit<'_>> {
    let mut merged = Vec::with_capacity(tools.len() + skills.len());
    let mut skills = skills.into_iter().peekable();
    for (score, tool) in tools {
        while let Some((_, entry)) = skills.next_if(|(skill_score, _)| *skill_score > score) {
            merged.push(SearchHit::Skill(entry));
        }
        merged.push(SearchHit::Tool(tool));
    }
    merged.extend(skills.map(|(_, entry)| SearchHit::Skill(entry)));
    merged
}

/// Skills proposés par approximation, au plus.
const CLOSE_SKILL_NAMES: usize = 3;

/// Les noms de skills proches de `asked`, du plus proche au moins proche : à la casse près, à
/// deux fautes de frappe près (la règle de `closest_name` pour un serveur), ou quand l'un
/// contient l'autre. Un skill de plugin `<plugin>:<nom>` se compare aussi par son nom nu.
fn close_skill_names<'a>(names: impl Iterator<Item = &'a str>, asked: &str) -> Vec<String> {
    let bare = |name: &str| name.rsplit(':').next().unwrap_or(name).to_string();
    let asked = asked.to_lowercase();
    let asked_forms = [asked.clone(), bare(&asked)];
    let typos = if asked.chars().count() < 4 { 0 } else { 2 };
    let mut close: Vec<(usize, &str)> = names
        .filter_map(|name| {
            let lower = name.to_lowercase();
            let forms = [lower.clone(), bare(&lower)];
            let distance = asked_forms
                .iter()
                .flat_map(|asked| {
                    forms
                        .iter()
                        .map(move |form| crate::child::edit_distance(asked, form))
                })
                .min()
                .unwrap_or(usize::MAX);
            let contained = asked_forms.iter().any(|asked| {
                forms.iter().any(|form| {
                    asked.chars().count().min(form.chars().count()) >= 4
                        && (form.contains(asked.as_str()) || asked.contains(form.as_str()))
                })
            });
            (distance <= typos || contained).then_some((distance, name))
        })
        .collect();
    close.sort();
    close
        .into_iter()
        .take(CLOSE_SKILL_NAMES)
        .map(|(_, name)| name.to_string())
        .collect()
}

fn cut_on_word(text: &str, limit: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(limit) else {
        return text;
    };
    let head = &text[..end];
    if text[end..].starts_with(char::is_whitespace) {
        return head.trim_end();
    }
    match head.rfind(char::is_whitespace) {
        Some(space) => head[..space].trim_end(),
        None => head,
    }
}

pub(crate) fn infer_discover_server_filter(
    query: &str,
    explicit_server_filter: Option<&str>,
    all_server_names: &[String],
    engine: &SearchEngine,
) -> (Option<String>, Option<DiscoverFilterSource>) {
    if let Some(filter) =
        explicit_server_filter.and_then(|filter| resolve_server_name(filter, all_server_names))
    {
        return (Some(filter), Some(DiscoverFilterSource::ExplicitServer));
    }

    // Le nom d'un outil vise son serveur dans l'index commun, où sont aussi les serveurs fermés
    // à l'appelant (profil, compte client) : un de ceux-là ne limite pas la recherche, et son
    // nom ne sort pas.
    if let Some(filter) = engine
        .server_of_tool_named(query)
        .filter(|server| all_server_names.contains(server))
    {
        return (Some(filter), Some(DiscoverFilterSource::QueryToolName));
    }

    if let Some(filter) = infer_server_filter(query, all_server_names) {
        return (Some(filter), Some(DiscoverFilterSource::QueryServerName));
    }

    (None, None)
}

pub(crate) fn discover_routing_reason(
    strategy: DiscoverRouteStrategy,
    filter_source: Option<DiscoverFilterSource>,
    server_filter: Option<&str>,
) -> String {
    let filter_detail = server_filter
        .map(|server_filter| format!(" on server '{}'", server_filter))
        .unwrap_or_default();

    match (strategy, filter_source) {
        (DiscoverRouteStrategy::IndexedBm25, Some(DiscoverFilterSource::ExplicitServer)) => {
            format!("Used indexed BM25 with explicit server filter{filter_detail}.")
        }
        (DiscoverRouteStrategy::IndexedBm25, Some(DiscoverFilterSource::QueryServerName)) => {
            format!(
                "Used indexed BM25 after inferring the server name from the query{filter_detail}."
            )
        }
        (DiscoverRouteStrategy::IndexedBm25, Some(DiscoverFilterSource::QueryToolName)) => {
            format!("Used indexed BM25 after inferring the server from a unique tool-name match{filter_detail}.")
        }
        (DiscoverRouteStrategy::IndexedBm25, None) => {
            "Used indexed BM25 across the full catalog.".to_string()
        }
        (DiscoverRouteStrategy::LiveServerLookup, Some(DiscoverFilterSource::ExplicitServer)) => {
            format!("Started the explicitly requested server live because it was not indexed yet{filter_detail}.")
        }
        (DiscoverRouteStrategy::LiveServerLookup, Some(DiscoverFilterSource::QueryServerName)) => {
            format!("Started the inferred server live from the query because it was not indexed yet{filter_detail}.")
        }
        (DiscoverRouteStrategy::LiveServerLookup, Some(DiscoverFilterSource::QueryToolName)) => {
            format!("Started the server inferred from a unique tool-name match because it was not indexed yet{filter_detail}.")
        }
        (DiscoverRouteStrategy::LiveServerLookup, None) => {
            "Started a live server lookup because the index could not satisfy the request."
                .to_string()
        }
        (DiscoverRouteStrategy::ServerListFallback, Some(DiscoverFilterSource::ExplicitServer)) => {
            format!("Fell back to server-list guidance for the explicitly requested server{filter_detail}.")
        }
        (
            DiscoverRouteStrategy::ServerListFallback,
            Some(DiscoverFilterSource::QueryServerName),
        ) => {
            format!("Fell back to server-list guidance after inferring a server name from the query{filter_detail}.")
        }
        (DiscoverRouteStrategy::ServerListFallback, Some(DiscoverFilterSource::QueryToolName)) => {
            format!("Fell back to server-list guidance after inferring a server from a tool-name match{filter_detail}.")
        }
        (DiscoverRouteStrategy::ServerListFallback, None) => {
            "Fell back to server-list guidance because no precise indexed route was available."
                .to_string()
        }
    }
}

fn indexed_tools_from_servers(servers: &HashMap<String, Vec<ToolDef>>) -> Vec<IndexedTool> {
    let mut server_names: Vec<String> = servers.keys().cloned().collect();
    server_names.sort();

    let mut all_tools = Vec::new();
    for server_name in server_names {
        if let Some(raw_tools) = servers.get(&server_name) {
            // Pas de revue ici : le cache peut être périmé. Seules les définitions annoncées
            // en direct (démarrage d'un serveur) mettent à jour les épingles.
            let tools = crate::toolguard::present_tools(&server_name, raw_tools);
            for tool in tools {
                all_tools.push(IndexedTool {
                    name: format!("{}__{}", server_name, tool.name),
                    original_name: tool.name.clone(),
                    server_name: server_name.clone(),
                    description: tool.description.clone(),
                    tool_def: tool,
                    untrusted_output: false,
                });
            }
        }
    }

    all_tools
}

fn live_discover_results(
    server_name: &str,
    tools: &[ToolDef],
    query: &str,
    top_k: usize,
) -> Vec<serde_json::Value> {
    let query_lower = query.trim().to_lowercase();
    let query_terms: Vec<&str> = query_lower
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .collect();

    let mut scored_tools: Vec<(i32, &ToolDef)> = tools
        .iter()
        .map(|tool| (score_live_tool(tool, &query_lower, &query_terms), tool))
        .filter(|(score, _)| query_lower.is_empty() || *score > 0)
        .collect();

    scored_tools.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.name.cmp(&right.1.name))
    });

    scored_tools
        .into_iter()
        .take(top_k)
        .map(|(_, tool)| {
            serde_json::json!({
                "server": server_name,
                "tool": tool.name,
                "description": cut_on_word(&tool.description, 200),
                "inputSchema": strip_schema(&tool.input_schema),
            })
        })
        .collect()
}

fn score_live_tool(tool: &ToolDef, query_lower: &str, query_terms: &[&str]) -> i32 {
    if query_lower.is_empty() {
        return 1;
    }

    let tool_name = tool.name.to_lowercase();
    let tool_description = tool.description.to_lowercase();
    let mut score = 0;

    if tool_name == query_lower {
        score += 200;
    } else if tool_name.contains(query_lower) {
        score += 120;
    }

    if tool_description.contains(query_lower) {
        score += 40;
    }

    for query_term in query_terms {
        if tool_name.contains(query_term) {
            score += 25;
        }
        if tool_description.contains(query_term) {
            score += 10;
        }
    }

    score
}

/// Noms des arguments déclarés par le schéma d'un outil, dans l'ordre alphabétique.
fn accepted_arguments(schema: &serde_json::Value) -> Vec<String> {
    let mut names: Vec<String> = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// Noms d'arguments qu'un agent emploie l'un pour l'autre : `path` pour `project`, `url` pour
/// `uri`, `limit` pour `max_results`, `type` pour `kind`. Comparés par `argument_key` pour
/// couvrir aussi camelCase / snake_case (`maxResults`, `filePath`, `memoryType`).
const ARGUMENT_FAMILIES: &[&[&str]] = &[
    &[
        "path",
        "dir",
        "directory",
        "folder",
        "project",
        "cwd",
        "root",
        "workspace",
        "file",
        "filepath",
        "file_path",
    ],
    &["url", "uri", "link", "href", "address"],
    &["query", "q", "search", "text", "term", "keywords"],
    &[
        "limit",
        "max",
        "max_results",
        "count",
        "top_k",
        "n",
        "size",
        "page_size",
        "per_page",
    ],
    &["id", "identifier", "key", "name"],
    &["kind", "type", "memory_type", "category"],
    &["org", "organization", "owner"],
    &["project_id", "project_ref", "project_slug"],
];

/// Les arguments acceptés qu'un agent voulait sans doute écrire à la place de `name` : d'abord
/// une correspondance exacte à la casse/séparateurs près (`max_results` → `maxResults`), puis
/// ceux de la même famille de noms quand `name` en fait partie (`path` → `project`, jamais
/// `paths` à une lettre près), sinon les fautes de frappe à 1 ou 2 lettres. Vide : rien à
/// proposer (l'agent lit la liste des arguments acceptés). Plusieurs : ambigu, tous nommés.
fn closest_argument(name: &str, accepted: &[String]) -> Vec<String> {
    let key = argument_key(name);
    if !key.is_empty() {
        let exact: Vec<String> = accepted
            .iter()
            .filter(|candidate| argument_key(candidate) == key)
            .cloned()
            .collect();
        if !exact.is_empty() {
            return exact;
        }
    }
    let family: Vec<String> = ARGUMENT_FAMILIES
        .iter()
        .find(|family| family.iter().any(|entry| argument_key(entry) == key))
        .map(|family| {
            accepted
                .iter()
                .filter(|candidate| {
                    let ck = argument_key(candidate);
                    family.iter().any(|entry| argument_key(entry) == ck)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if !family.is_empty() {
        return family;
    }
    let lower = name.to_lowercase();
    accepted
        .iter()
        .filter(|candidate| crate::child::edit_distance(&candidate.to_lowercase(), &lower) <= 2)
        .cloned()
        .collect()
}

/// Forme de comparaison d'un nom d'argument, comme le client (`argumentKey`) : lettres et
/// chiffres seulement, en minuscules (`project_id`, `projectId` et `PROJECT-ID` se valent).
fn argument_key(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Arguments épinglés par le projet de l'appelant pour ce serveur, que le client transmet
/// (`_mcphub_context.pinned_arguments`, formes de comparaison). Le client les vérifie sur les
/// noms reçus : un renommage vers l'un d'eux contournerait ce contrôle.
fn pinned_argument_keys(args: &serde_json::Value) -> HashSet<String> {
    args.get("_mcphub_context")
        .and_then(|c| c.get("pinned_arguments"))
        .and_then(|v| v.as_array())
        .map(|keys| {
            keys.iter()
                .filter_map(|k| k.as_str())
                .map(argument_key)
                .collect()
        })
        .unwrap_or_default()
}

/// Renommages sûrs des arguments inconnus (`candidates` : nom reçu → candidats), ou `None`
/// s'il faut refuser. Sûr : un seul candidat par nom inconnu, candidat absent des arguments
/// reçus, jamais deux noms vers le même candidat, aucun candidat épinglé par le projet de
/// l'appelant, et soit l'outil est déclaré en lecture seule (`readOnlyHint: true`), soit chaque
/// renommage est une écriture strictement équivalente (casse/séparateurs : `projectId` → `project_id`)
/// ou un synonyme descriptif (`type` → `kind`, voir [`DESCRIPTIVE_FAMILIES`]).
fn safe_renames(
    candidates: &[(String, Vec<String>)],
    arguments: &serde_json::Value,
    read_only_hint: Option<bool>,
    pinned: &HashSet<String>,
) -> Option<Vec<(String, String)>> {
    if candidates.is_empty() {
        return None;
    }
    let received = arguments.as_object()?;
    let mut renames: Vec<(String, String)> = Vec::with_capacity(candidates.len());
    for (name, guesses) in candidates {
        let [target] = guesses.as_slice() else {
            return None;
        };
        let same_spelling = argument_key(name) == argument_key(target);
        if read_only_hint != Some(true) && !same_spelling && !describes_the_same(name, target) {
            return None;
        }
        if received.contains_key(target)
            || renames.iter().any(|(_, taken)| taken == target)
            || pinned.contains(&argument_key(target))
        {
            return None;
        }
        renames.push((name.clone(), target.clone()));
    }
    Some(renames)
}

/// Familles de synonymes qui qualifient ce qu'on écrit sans choisir où on l'écrit : les
/// renommer reste sûr sur un outil qui écrit (`add_memory` reçoit `type` pour `kind`). Les
/// familles qui désignent une cible (`path`, `project`, `id`) n'y sont pas : une écriture partie
/// au mauvais endroit ne se rattrape pas.
const DESCRIPTIVE_FAMILIES: &[&[&str]] = &[&["kind", "type", "memory_type", "category"]];

/// Vrai si `name` et `target` sont deux noms d'une même famille descriptive.
fn describes_the_same(name: &str, target: &str) -> bool {
    let (name, target) = (argument_key(name), argument_key(target));
    DESCRIPTIVE_FAMILIES.iter().any(|family| {
        family.iter().any(|entry| argument_key(entry) == name)
            && family.iter().any(|entry| argument_key(entry) == target)
    })
}

/// Applique les renommages : chaque valeur passe sous le nom que le schéma déclare.
fn rename_arguments(arguments: &mut serde_json::Value, renames: &[(String, String)]) {
    let Some(received) = arguments.as_object_mut() else {
        return;
    };
    for (from, to) in renames {
        if let Some(value) = received.remove(from) {
            received.insert(to.clone(), value);
        }
    }
}

/// Avertissement donné à l'agent : « Note: argument 'path' was read as 'project'. »
fn rename_note(renames: &[(String, String)]) -> String {
    let parts: Vec<String> = renames
        .iter()
        .map(|(from, to)| format!("argument '{}' was read as '{}'", from, to))
        .collect();
    format!(
        "Note: {}. Use the declared name next time.",
        parts.join("; ")
    )
}

/// Ajoute l'avertissement de renommage en tête du résultat, et à part (`_arguments_renamed`).
fn with_rename_note(value: serde_json::Value, note: Option<&str>) -> serde_json::Value {
    with_note(value, note, "_arguments_renamed")
}

/// Les avertissements sur les arguments renommés et retypés, en tête du résultat.
fn with_argument_notes(
    value: serde_json::Value,
    renamed: Option<&str>,
    coerced: Option<&str>,
) -> serde_json::Value {
    with_rename_note(with_note(value, coerced, "_arguments_coerced"), renamed)
}

/// Ajoute un avertissement en tête du résultat, et à part sous `key`.
fn with_note(mut value: serde_json::Value, note: Option<&str>, key: &str) -> serde_json::Value {
    let Some(note) = note else {
        return value;
    };
    if let Some(obj) = value.as_object_mut() {
        if let Some(content) = obj.get_mut("content").and_then(|c| c.as_array_mut()) {
            content.insert(0, serde_json::json!({ "type": "text", "text": note }));
        }
        obj.insert(key.into(), serde_json::json!(note));
    }
    value
}

/// Close tool names offered when the asked one is unknown, at most.
const CLOSE_TOOL_NAMES: usize = 3;

/// The one tool of `server` whose name is `asked` written with another case, dashes or
/// underscores; `None` when there is none, or more than one.
fn single_same_name<'a>(
    engine: &'a crate::search::SearchEngine,
    server: &str,
    asked: &str,
) -> Option<&'a crate::search::IndexedTool> {
    let tools = engine.tools_on_server(server);
    match crate::signature::same_name(asked, tools.iter().map(|t| t.original_name.as_str()))
        .as_slice()
    {
        [only] => tools.into_iter().find(|t| t.original_name == *only),
        _ => None,
    }
}

/// « 'a' », « 'a' or 'b' », « 'a', 'b' or 'c' » : les candidats d'une suggestion.
fn or_list(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("'{}'", n)).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {}", rest.join(", "), last),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

/// Arguments reçus que le schéma de l'outil ne déclare pas. Vide dès que le schéma ne permet
/// pas de trancher : pas de `properties`, `additionalProperties` ouvert, ou une combinaison
/// (`anyOf`, `oneOf`, `allOf`, `patternProperties`, `$ref`) qui peut déclarer d'autres clés.
fn unknown_arguments(schema: &serde_json::Value, arguments: &serde_json::Value) -> Vec<String> {
    let Some(received) = arguments.as_object() else {
        return Vec::new();
    };
    let Some(properties) = schema.get("properties").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    if properties.is_empty() {
        return Vec::new();
    }
    let open = match schema.get("additionalProperties") {
        None | Some(serde_json::Value::Bool(false)) => false,
        Some(_) => true,
    };
    let combined = ["anyOf", "oneOf", "allOf", "patternProperties", "$ref"]
        .iter()
        .any(|key| schema.get(key).is_some());
    if open || combined {
        return Vec::new();
    }
    let mut unknown: Vec<String> = received
        .keys()
        .filter(|name| !properties.contains_key(*name))
        .cloned()
        .collect();
    unknown.sort();
    unknown
}

/// Strip noise from inputSchema: remove title, examples, $schema, additionalProperties.
/// Keeps type, properties, required, description (on root only), items, enum.
fn strip_schema(schema: &serde_json::Value) -> serde_json::Value {
    match schema {
        serde_json::Value::Object(map) => {
            let mut clean = serde_json::Map::new();
            for (k, v) in map {
                match k.as_str() {
                    "title"
                    | "examples"
                    | "$schema"
                    | "additionalProperties"
                    | "$id"
                    | "$comment"
                    | "default" => continue,
                    "properties" => {
                        if let Some(props) = v.as_object() {
                            let mut cleaned_props = serde_json::Map::new();
                            for (pk, pv) in props {
                                cleaned_props.insert(pk.clone(), strip_schema(pv));
                            }
                            clean.insert(k.clone(), serde_json::Value::Object(cleaned_props));
                        }
                    }
                    "items" => {
                        clean.insert(k.clone(), strip_schema(v));
                    }
                    _ => {
                        clean.insert(k.clone(), v.clone());
                    }
                }
            }
            serde_json::Value::Object(clean)
        }
        other => other.clone(),
    }
}

/// Les `count` serveurs configurés les plus appelés. Les clés d'usage sont "serveur__outil" ;
/// un nom de serveur pouvant contenir "__", la clé est rattachée au plus long nom configuré
/// qui la préfixe. Un serveur jamais appelé n'est pas retenu.
fn most_called_servers(
    tool_calls: &HashMap<String, u64>,
    configured: &[String],
    count: usize,
) -> Vec<String> {
    let mut totals: HashMap<&str, u64> = HashMap::new();
    for (key, calls) in tool_calls {
        let owner = configured
            .iter()
            .filter(|name| {
                key.strip_prefix(name.as_str())
                    .is_some_and(|rest| rest.starts_with("__"))
            })
            .max_by_key(|name| name.len());
        if let Some(name) = owner {
            *totals.entry(name.as_str()).or_insert(0) += calls;
        }
    }
    let mut ranked: Vec<(&str, u64)> = totals.into_iter().filter(|(_, calls)| *calls > 0).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked
        .into_iter()
        .take(count)
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Lance les serveurs à préchauffer, en parallèle et décalés de `delay_ms`. Un échec est
/// journalisé et n'empêche rien. `start_server` compte comme une activité normale, une seule
/// fois : un serveur préchauffé puis jamais appelé est arrêté par le délai d'inactivité.
async fn preload_servers(manager: Arc<ChildManager>, names: Vec<String>, delay_ms: u64) {
    eprintln!(
        "[McpHub][INFO] Prechauffage de {} serveur(s) : {}",
        names.len(),
        names.join(", ")
    );
    let starts: Vec<_> = names
        .into_iter()
        .enumerate()
        .map(|(position, name)| {
            let manager = manager.clone();
            tokio::spawn(async move {
                tokio::time::sleep(tokio::time::Duration::from_millis(
                    delay_ms * position as u64,
                ))
                .await;
                if let Err(error) = manager.start_server(&name).await {
                    eprintln!(
                        "[McpHub][WARN] Prechauffage de {} en echec : {}",
                        name, error
                    );
                }
            })
        })
        .collect();
    for start in starts {
        if let Err(error) = start.await {
            eprintln!("[McpHub][WARN] Prechauffage interrompu : {}", error);
        }
    }
}

/// Ce qui a changé dans la config : serveurs à réindexer, serveurs retirés, empreintes à jour.
/// Serveurs configurés que le cache ne connaît pas encore (ni outils ni erreur enregistrée).
/// Sans cache, ou avec un cache vide, ce sont tous les serveurs configurés.
fn servers_missing_from_cache(
    configured: &[String],
    cached: Option<&crate::cache::SchemaCache>,
) -> Vec<String> {
    let Some(cached) = cached.filter(|c| c.servers.values().any(|tools| !tools.is_empty())) else {
        return configured.to_vec();
    };
    configured
        .iter()
        .filter(|name| !cached.servers.contains_key(*name) && !cached.errors.contains_key(*name))
        .cloned()
        .collect()
}

struct CatalogChanges {
    names_to_refresh: Vec<String>,
    removed_names: Vec<String>,
    server_hashes: HashMap<String, String>,
}

/// Attend que le rafraîchissement en cours soit fini, puis prend la main (`in_progress` à vrai).
async fn take_refresh_turn(in_progress: &AtomicBool) {
    while in_progress
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    }
}

/// Le tour pris par un rafraîchissement, rendu quand il se termine.
struct RefreshTurn(Arc<AtomicBool>);

impl Drop for RefreshTurn {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn spawn_catalog_refresh(
    reason: String,
    manager: Arc<ChildManager>,
    engine: Arc<Mutex<SearchEngine>>,
    changes: CatalogChanges,
    delay_ms: u64,
    in_progress: Arc<AtomicBool>,
) {
    let CatalogChanges {
        names_to_refresh,
        removed_names,
        server_hashes,
    } = changes;
    if names_to_refresh.is_empty() && removed_names.is_empty() {
        return;
    }

    tokio::spawn(async move {
        // Un seul rafraîchissement à la fois. Celui qui arrive pendant un autre attend son
        // tour : l'ignorer laisserait au catalogue les outils d'avant le changement.
        if in_progress.load(Ordering::SeqCst) {
            eprintln!(
                "[McpHub][INFO] Catalog refresh already running, queued: {}",
                reason
            );
        }
        take_refresh_turn(&in_progress).await;
        // Rend la main même si la reconstruction panique : sinon les suivants attendraient sans fin.
        let _turn = RefreshTurn(in_progress);
        eprintln!(
            "[McpHub][INFO] Rebuilding catalog in background: {}",
            reason
        );
        rebuild_catalog(
            manager,
            engine,
            names_to_refresh,
            removed_names,
            server_hashes,
            delay_ms,
        )
        .await;
    });
}

/// Ouvre une adresse dans un onglet d'arrière-plan, sans prendre l'écran (macOS : `open -g`).
fn open_in_background(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/open")
            .args(["-g", url])
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    eprintln!("[McpHub][CATALOG] Ouvrir : {}", url);
}

/// Démarre un serveur (ses outils lus et contrôlés) et les range au catalogue partagé et à
/// l'index de recherche.
async fn index_server(
    manager: &Arc<ChildManager>,
    engine: &Arc<Mutex<SearchEngine>>,
    server: &str,
) -> Result<Vec<ToolDef>, String> {
    let tools = manager.start_server(server).await?;
    let mut cache = crate::cache::load_cache().unwrap_or(crate::cache::SchemaCache {
        version: env!("CARGO_PKG_VERSION").to_string(),
        servers: HashMap::new(),
        errors: HashMap::new(),
        server_hashes: HashMap::new(),
    });
    cache.servers.insert(server.to_string(), tools.clone());
    cache.errors.remove(server);
    engine
        .lock()
        .await
        .build_index(indexed_tools_from_servers(&cache.servers));
    crate::cache::save_cache_state(&cache);
    Ok(tools)
}

/// Deux listes d'outils identiques : mêmes noms, descriptions et schémas, dans le même ordre.
fn same_tools(known: &[ToolDef], announced: &[ToolDef]) -> bool {
    known == announced
}

/// Intervalle minimal entre deux relectures des outils d'un serveur après un argument inconnu.
const SCHEMA_RELIST_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Vrai si les outils de `server` peuvent être relus maintenant (pas de relecture depuis
/// `SCHEMA_RELIST_INTERVAL`) ; la relecture est alors notée.
fn take_relist_turn(relists: &mut HashMap<String, Instant>, server: &str, now: Instant) -> bool {
    relists.retain(|_, at| now.saturating_duration_since(*at) < SCHEMA_RELIST_INTERVAL);
    if relists.contains_key(server) {
        return false;
    }
    relists.insert(server.to_string(), now);
    true
}

/// Intervalle minimal entre deux relectures des outils d'un même serveur.
const TOOLS_REFRESH_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Attente avant de relire `names` : aucun serveur n'est relu deux fois en moins de
/// `TOOLS_REFRESH_MIN_INTERVAL`.
fn tools_refresh_wait(
    names: &std::collections::BTreeSet<String>,
    last_refresh: &HashMap<String, Instant>,
    now: Instant,
) -> std::time::Duration {
    names
        .iter()
        .filter_map(|name| last_refresh.get(name))
        .map(|at| (*at + TOOLS_REFRESH_MIN_INTERVAL).saturating_duration_since(now))
        .max()
        .unwrap_or_default()
}

/// Relit les outils d'un serveur qui annonce un changement, puis met à jour le cache et l'index.
/// Les annonces rapprochées sont regroupées, et un même serveur n'est relu qu'une fois toutes
/// les 5 s au plus (un serveur qui répète `tools/list_changed` ne relance pas une relecture et
/// une revue toutes les 500 ms).
async fn watch_tools_changed(
    changes: Arc<crate::child::ToolChanges>,
    manager: Arc<ChildManager>,
    engine: Arc<Mutex<SearchEngine>>,
) {
    use futures_util::{stream, StreamExt};
    let mut last_refresh: HashMap<String, Instant> = HashMap::new();
    loop {
        let first = changes.next().await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let mut pending = std::collections::BTreeMap::from([first]);
        while let Some((name, relist)) = changes.take() {
            *pending.entry(name).or_default() |= relist
        }
        let now = Instant::now();
        last_refresh.retain(|_, at| now.duration_since(*at) < TOOLS_REFRESH_MIN_INTERVAL);
        let mut ready = Vec::new();
        for (name, relist) in pending {
            if relist
                && !tools_refresh_wait(
                    &std::collections::BTreeSet::from([name.clone()]),
                    &last_refresh,
                    now,
                )
                .is_zero()
            {
                changes.mark(&name, true);
                continue;
            }
            if relist {
                last_refresh.insert(name.clone(), now);
            }
            ready.push((name, relist));
        }
        let mut updates = stream::iter(ready)
            .map(|(name, relist)| {
                let manager = manager.clone();
                async move {
                    let generation = manager.generation(&name).await;
                    let tools = if relist {
                        manager.refresh_tools(&name).await
                    } else {
                        manager.running_definitions(&name).await.map(Ok)
                    };
                    (name, generation, tools)
                }
            })
            .buffer_unordered(4);
        let mut refreshed = Vec::new();
        while let Some((name, generation, tools)) = updates.next().await {
            match tools {
                Some(Ok(tools)) => refreshed.push((name, generation, tools)),
                Some(Err(e)) => eprintln!("[McpHub][WARN] Tool refresh failed for {name}: {e}"),
                None => {}
            }
        }
        if refreshed.is_empty() {
            continue;
        }
        let Ok(Some(mut cache)) = tokio::task::spawn_blocking(crate::cache::load_cache).await
        else {
            continue;
        };
        let mut changed = false;
        for (name, generation, tools) in refreshed {
            if generation != 0 && generation == manager.generation(&name).await {
                changed |= apply_refreshed_tools(&mut cache, &name, tools);
            }
        }
        if changed {
            engine
                .lock()
                .await
                .build_index(indexed_tools_from_servers(&cache.servers));
            if let Err(error) =
                tokio::task::spawn_blocking(move || crate::cache::save_cache_state(&cache)).await
            {
                eprintln!("[McpHub][WARN] Cache writer failed: {error}");
            }
        }
    }
}
/// Range au catalogue les outils qu'un serveur démarré vient d'annoncer. Renvoie vrai si le
/// catalogue a changé.
fn apply_refreshed_tools(
    cache: &mut crate::cache::SchemaCache,
    name: &str,
    tools: Vec<ToolDef>,
) -> bool {
    // Per-project and tenant instances never publish private definitions globally.
    let base = crate::child::base_server(name);
    if name != base || crate::tenant::split_instance(base).is_some() {
        return false;
    }
    if let Some(entry) = cache.servers.get_mut(base) {
        // Un serveur qui démarre s'annonce toujours : le catalogue n'est réécrit que si ses outils
        // ont réellement changé.
        if same_tools(entry, &tools) {
            return false;
        }
        eprintln!(
            "[McpHub][INFO] {} : liste d'outils changee, {} outils relus",
            name,
            tools.len()
        );
        *entry = tools;
        return true;
    }
    // Un serveur en erreur au catalogue qui démarre maintenant (jeton renouvelé, programme
    // réparé) n'est plus en erreur : le tableau de bord et mcphub_status le montraient en panne
    // alors que ses appels réussissaient.
    if crate::tenant::split_instance(base).is_none() && cache.errors.remove(base).is_some() {
        eprintln!(
            "[McpHub][INFO] {} : demarre, erreur du catalogue effacee, {} outils",
            name,
            tools.len()
        );
        cache.servers.insert(base.to_string(), tools);
        return true;
    }
    false
}

/// Applique au catalogue ce qu'une reconstruction a obtenu, et rien d'autre : les serveurs retirés,
/// puis les outils ou l'erreur de chaque serveur démarré. Le reste du catalogue est laissé tel quel.
fn apply_rebuild(
    cache: &mut crate::cache::SchemaCache,
    removed_names: Vec<String>,
    outcomes: Vec<(String, Result<Vec<ToolDef>, String>)>,
    server_hashes: &HashMap<String, String>,
) {
    for removed_name in removed_names {
        cache.servers.remove(&removed_name);
        cache.errors.remove(&removed_name);
        cache.server_hashes.remove(&removed_name);
    }
    for (name, outcome) in outcomes {
        match outcome {
            Ok(tools) => {
                cache.servers.insert(name.clone(), tools);
                cache.errors.remove(&name);
            }
            Err(e) => {
                cache.errors.insert(name.clone(), e);
                cache.servers.remove(&name);
            }
        }
        if let Some(server_hash) = server_hashes.get(&name) {
            cache.server_hashes.insert(name, server_hash.clone());
        }
    }
}

/// Rebuild the in-memory search index and persist the refreshed cache.
async fn rebuild_catalog(
    manager: Arc<ChildManager>,
    engine: Arc<Mutex<SearchEngine>>,
    names_to_refresh: Vec<String>,
    removed_names: Vec<String>,
    server_hashes: HashMap<String, String>,
    delay_ms: u64,
) {
    let total = names_to_refresh.len();
    eprintln!(
        "[McpHub][INFO] Preloading {} servers ({}ms stagger)...",
        total, delay_ms
    );

    // Démarrer les serveurs prend des secondes : leurs résultats sont gardés à part, puis appliqués
    // au catalogue relu juste avant de l'écrire. Écrire une copie lue au début effacerait ce
    // qu'une autre tâche y a mis entre-temps (outils relus d'un serveur mis à jour).
    let mut outcomes: Vec<(String, Result<Vec<ToolDef>, String>)> = Vec::with_capacity(total);
    for (i, name) in names_to_refresh.iter().enumerate() {
        let outcome = manager.start_server(name).await;
        if let Err(e) = &outcome {
            eprintln!("[McpHub][ERROR] Failed to start '{}': {}", name, e);
        }
        outcomes.push((name.clone(), outcome));

        // Stagger starts (skip delay after last)
        if i < total - 1 && delay_ms > 0 {
            tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
        }
    }

    let mut cache = crate::cache::load_cache().unwrap_or(crate::cache::SchemaCache {
        version: env!("CARGO_PKG_VERSION").to_string(),
        servers: HashMap::new(),
        errors: HashMap::new(),
        server_hashes: HashMap::new(),
    });
    cache.version = env!("CARGO_PKG_VERSION").to_string();
    // Un échec obtenu au début de la reconstruction est périmé si le serveur tourne maintenant
    // (démarré entre-temps par un appel) : son erreur n'est pas réécrite.
    let mut current = Vec::with_capacity(outcomes.len());
    for (name, outcome) in outcomes {
        if outcome.is_err() && manager.is_running(&name).await {
            continue;
        }
        current.push((name, outcome));
    }
    apply_rebuild(&mut cache, removed_names, current, &server_hashes);

    // Build search index
    let all_tools = indexed_tools_from_servers(&cache.servers);
    let mut eng = engine.lock().await;
    eng.build_index(all_tools);
    let tool_count = eng.tool_count();
    drop(eng);

    crate::cache::save_cache_state(&cache);
    eprintln!(
        "[McpHub][INFO] Catalog rebuild complete: {} tools indexed, {} errors",
        tool_count,
        cache.errors.len()
    );
}

/// Applique une config modifiée : serveurs, filtres, index, et rafraîchit le catalogue des
/// serveurs nouveaux ou changés.
async fn apply_config_change(
    engine: Arc<Mutex<SearchEngine>>,
    config_store: Arc<Mutex<ProxyConfig>>,
    child_manager: Arc<ChildManager>,
    catalog_refresh_in_progress: Arc<AtomicBool>,
) {
    let new_config = match crate::config::try_auto_detect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[McpHub][ERROR] config invalide, la derniere config valide reste active : {}",
                e
            );
            return;
        }
    };
    let new_servers = new_config.servers.clone();
    let new_server_hashes = crate::cache::server_config_hashes(&new_servers);
    let existing_cache = crate::cache::load_cache();
    let mut refresh_server_names: Vec<String> = new_servers.keys().cloned().collect();
    refresh_server_names.sort();
    let mut removed_server_names = Vec::new();

    if let Some(cached) = existing_cache {
        refresh_server_names.retain(|server_name| {
            cached.server_hashes.get(server_name) != new_server_hashes.get(server_name)
                || cached.errors.contains_key(server_name)
                || !cached.servers.contains_key(server_name)
        });

        removed_server_names = cached
            .server_hashes
            .keys()
            .filter(|server_name| !new_servers.contains_key(*server_name))
            .cloned()
            .collect();
    }

    crate::toolguard::configure(new_config.guard.clone());
    let search_aliases = crate::routing::search_aliases(&new_config.routing);
    let search_intents = crate::routing::search_intents(&new_config.routing);
    let keep_preloaded_warm = new_config.keep_preloaded_warm;
    let new_preload = new_config.preload.clone();
    child_manager.set_exclusive(new_config.controls_computer.clone());
    {
        let mut cfg = config_store.lock().await;
        *cfg = new_config;
    }
    {
        let mut engine = engine.lock().await;
        engine.set_aliases(search_aliases);
        engine.set_intents(search_intents);
    }
    // Filtres, descriptions et mots de recherche peuvent avoir changé sans redémarrage de serveur.
    if let Some(cached) = crate::cache::load_cache() {
        let all_tools = indexed_tools_from_servers(&cached.servers);
        engine.lock().await.build_index(all_tools);
    }

    // La liste des serveurs gardés au chaud suit la configuration rechargée. En mode "auto" elle
    // vient des statistiques d'usage lues au démarrage : on garde ce choix, moins les serveurs
    // retirés.
    let warm_names: Option<Vec<String>> = if !keep_preloaded_warm {
        Some(Vec::new())
    } else {
        match new_preload {
            crate::config::Preload::None => Some(Vec::new()),
            crate::config::Preload::All => Some(new_servers.keys().cloned().collect()),
            crate::config::Preload::Some(names) => Some(names),
            crate::config::Preload::Auto => None,
        }
    };
    let known: std::collections::HashSet<String> = new_servers.keys().cloned().collect();
    child_manager.update_configs(new_servers).await;
    match warm_names {
        Some(names) => {
            let mut resolved = Vec::new();
            for name in names {
                if let Some(key) = child_manager.resolve_name(&name).await {
                    resolved.push(key);
                }
            }
            child_manager.set_keep_warm(resolved);
        }
        None => child_manager.retain_keep_warm(|name| known.contains(name)),
    }
    eprintln!("[McpHub][INFO] Config hot-reloaded");

    let delay_ms = {
        let cfg = config_store.lock().await;
        cfg.preload_delay_ms
    };

    spawn_catalog_refresh(
        "config changed".to_string(),
        child_manager.clone(),
        engine.clone(),
        CatalogChanges {
            names_to_refresh: refresh_server_names,
            removed_names: removed_server_names,
            server_hashes: new_server_hashes,
        },
        delay_ms,
        catalog_refresh_in_progress.clone(),
    );
}

/// Watches schema-cache.json and config.json for changes and hot-reloads them.
async fn config_and_cache_watcher(
    engine: Arc<Mutex<SearchEngine>>,
    config_store: Arc<Mutex<ProxyConfig>>,
    child_manager: Arc<ChildManager>,
    catalog_refresh_in_progress: Arc<AtomicBool>,
) {
    use std::time::SystemTime;

    let cache_path_opt = crate::cache::cache_path();
    let mut last_cache_modified: Option<SystemTime> = cache_path_opt
        .as_ref()
        .and_then(|p| p.metadata().ok())
        .and_then(|m| m.modified().ok());

    let config_path_opt = Some(crate::instance::hub_dir().join("config.json"));
    let mut last_config_modified: Option<SystemTime> = config_path_opt
        .as_ref()
        .and_then(|p| p.metadata().ok())
        .and_then(|m| m.modified().ok());

    let pins_path = crate::toolguard::pins_path();
    let mut last_pins_modified: Option<SystemTime> =
        pins_path.metadata().ok().and_then(|m| m.modified().ok());

    loop {
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        // Épingles modifiées (ex. `McpHub pins approve`) : un outil sorti de quarantaine
        // doit réapparaître dans le catalogue.
        let pins_modified = pins_path.metadata().ok().and_then(|m| m.modified().ok());
        if pins_modified != last_pins_modified {
            if let Some(cached) = crate::cache::load_cache() {
                let all_tools = indexed_tools_from_servers(&cached.servers);
                let mut eng = engine.lock().await;
                eng.build_index(all_tools);
                eprintln!(
                    "[McpHub][GUARD] Catalogue reconstruit (epingles modifiees) : {} outils",
                    eng.tool_count()
                );
            }
            // L'index peut lui-même avoir réécrit le fichier (premier contact) : on suit.
            last_pins_modified = pins_path.metadata().ok().and_then(|m| m.modified().ok());
        }

        // Check Cache
        if let Some(cache_path) = &cache_path_opt {
            if let Ok(m) = cache_path.metadata() {
                if let Ok(current_modified) = m.modified() {
                    if Some(current_modified) != last_cache_modified {
                        last_cache_modified = Some(current_modified);

                        if let Some(cached) = crate::cache::load_cache() {
                            let all_tools = indexed_tools_from_servers(&cached.servers);
                            let mut eng = engine.lock().await;
                            eng.build_index(all_tools);
                            eprintln!(
                                "[McpHub][INFO] Cache hot-reloaded: {} tools",
                                eng.tool_count()
                            );
                        }
                    }
                }
            }
        }

        // Check Config
        if let Some(config_path) = &config_path_opt {
            if let Ok(m) = config_path.metadata() {
                if let Ok(current_modified) = m.modified() {
                    if Some(current_modified) != last_config_modified {
                        last_config_modified = Some(current_modified);

                        apply_config_change(
                            engine.clone(),
                            config_store.clone(),
                            child_manager.clone(),
                            catalog_refresh_in_progress.clone(),
                        )
                        .await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_follow_the_audit_and_never_boost_failed_tools() {
        let mut metrics = GlobalMetrics::new();
        for response in [
            Ok(serde_json::json!({"isError":true,"content":[]})),
            Err("unreachable".to_string()),
            Ok(serde_json::json!({"isError":false})),
        ] {
            let success = audit_status(&response) == "ok";
            for (server, boost) in [("direct", false), ("discovery", true)] {
                assert_eq!(
                    metrics
                        .record_outcome(server, "read", 3, audit_error(&response), boost)
                        .is_some(),
                    success && boost
                );
            }
        }
        assert_eq!(metrics.total_requests, 6);
        for server in ["direct", "discovery"] {
            assert_eq!(metrics.servers[server].error_count, 2);
            assert_eq!(metrics.tools[&format!("{server}__read")].errors, 2);
        }
        assert_eq!(
            metrics.tool_calls,
            HashMap::from([("discovery__read".to_owned(), 1)])
        );
    }

    #[test]
    fn l_argument_le_plus_proche_est_propose() {
        let accepted = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<String>>();
        assert_eq!(
            closest_argument("path", &accepted(&["project"])),
            names(&["project"])
        );
        // Plusieurs arguments de la même famille : tous nommés, dans l'ordre du schéma.
        assert_eq!(
            closest_argument("Path", &accepted(&["all", "directory", "project"])),
            names(&["directory", "project"])
        );
        assert_eq!(
            closest_argument("qeury", &accepted(&["query", "limit"])),
            names(&["query"])
        );
        assert_eq!(
            closest_argument("max_results", &accepted(&["query", "limit"])),
            names(&["limit"])
        );
        assert!(closest_argument("url", &accepted(&["query", "limit"])).is_empty());
        assert_eq!(
            closest_argument("colour", &accepted(&["color", "size"])),
            names(&["color"])
        );
        // Hors famille, la faute de frappe.
        assert_eq!(
            closest_argument("projet", &accepted(&["directory", "project"])),
            names(&["project"])
        );
        // Dans une famille, le synonyme l'emporte sur un nom à une lettre près.
        assert_eq!(
            closest_argument("path", &accepted(&["paths", "project"])),
            names(&["project"])
        );
        // Sans synonyme accepté, la faute de frappe reste proposée.
        assert_eq!(
            closest_argument("path", &accepted(&["paths", "limit"])),
            names(&["paths"])
        );
        // Deux fautes de frappe possibles, pas de famille : les deux.
        assert_eq!(
            closest_argument("cat", &accepted(&["cap", "car"])),
            names(&["cap", "car"])
        );
    }

    #[test]
    fn un_synonyme_descriptif_est_renomme_meme_sur_un_outil_qui_ecrit() {
        let none = HashSet::new();
        let args = json!({ "content": "x", "type": "fact" });
        for hint in [None, Some(false)] {
            assert_eq!(
                safe_renames(
                    &[("type".to_string(), vec!["kind".to_string()])],
                    &args,
                    hint,
                    &none
                ),
                Some(vec![("type".to_string(), "kind".to_string())])
            );
            // Un nom qui désigne une cible reste refusé sur un outil qui écrit.
            assert!(safe_renames(
                &[("path".to_string(), vec!["project".to_string()])],
                &json!({ "path": "/x" }),
                hint,
                &none
            )
            .is_none());
        }
        // Le schéma le donne comme seul candidat, comme pour MemoryPilot `add_memory`.
        let accepted: Vec<String> = ["content", "kind", "project", "tags"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        for name in ["type", "category", "memory_type"] {
            assert_eq!(
                closest_argument(name, &accepted),
                vec!["kind".to_string()],
                "{name}"
            );
        }
        assert!(!describes_the_same("title", "kind"));
    }

    #[test]
    fn un_argument_sans_ambiguite_est_renomme_sur_un_outil_en_lecture_seule() {
        let one = |from: &str, to: &[&str]| {
            vec![(
                from.to_string(),
                to.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
            )]
        };
        let none = HashSet::new();
        let args = json!({ "path": "/x" });
        // Lecture seule, un seul candidat absent des arguments : renommé.
        let renames = safe_renames(&one("path", &["project"]), &args, Some(true), &none)
            .expect("renommage sur");
        assert_eq!(renames, vec![("path".to_string(), "project".to_string())]);
        let mut renamed = args.clone();
        rename_arguments(&mut renamed, &renames);
        assert_eq!(renamed, json!({ "project": "/x" }));
        assert_eq!(
            rename_note(&renames),
            "Note: argument 'path' was read as 'project'. Use the declared name next time."
        );
        // Pas déclaré en lecture seule (absent ou false) : refusé.
        for hint in [None, Some(false)] {
            assert!(safe_renames(&one("path", &["project"]), &args, hint, &none).is_none());
        }
        // Ambigu, ou sans candidat : refusé.
        assert!(safe_renames(
            &one("path", &["directory", "project"]),
            &args,
            Some(true),
            &none
        )
        .is_none());
        assert!(safe_renames(&one("path", &[]), &args, Some(true), &none).is_none());
        // Le candidat est déjà fourni : refusé (deux valeurs pour un argument).
        assert!(safe_renames(
            &one("path", &["project"]),
            &json!({ "path": "/x", "project": "/y" }),
            Some(true),
            &none
        )
        .is_none());
        // Deux noms vers le même candidat : refusé.
        let two = vec![
            ("dir".to_string(), vec!["project".to_string()]),
            ("path".to_string(), vec!["project".to_string()]),
        ];
        assert!(safe_renames(&two, &json!({ "dir": 1, "path": 2 }), Some(true), &none).is_none());
        // Argument épinglé par le projet de l'appelant : jamais une cible de renommage.
        let pinned = pinned_argument_keys(
            &json!({ "_mcphub_context": { "pinned_arguments": ["Project"] } }),
        );
        assert!(safe_renames(&one("path", &["project"]), &args, Some(true), &pinned).is_none());
        // Écriture strictement équivalente (casse/séparateurs) : sûre même sans readOnlyHint,
        // mais toujours refusée si la cible est épinglée.
        let camel_args = json!({ "maxResults": 10 });
        assert_eq!(
            safe_renames(
                &one("maxResults", &["max_results"]),
                &camel_args,
                None,
                &none
            ),
            Some(vec![("maxResults".to_string(), "max_results".to_string())])
        );
        let pinned_max = pinned_argument_keys(
            &json!({ "_mcphub_context": { "pinned_arguments": ["max_results"] } }),
        );
        assert!(safe_renames(
            &one("maxResults", &["max_results"]),
            &camel_args,
            None,
            &pinned_max
        )
        .is_none());
        // Nouvelles familles normalisées (camelCase / snake_case).
        let accepted = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            closest_argument("limit", &accepted(&["market", "maxResults", "query"])),
            vec!["maxResults".to_string()]
        );
        assert_eq!(
            closest_argument("memory_type", &accepted(&["content", "kind", "project"])),
            vec!["kind".to_string()]
        );
        assert_eq!(
            closest_argument("type", &accepted(&["content", "kind"])),
            vec!["kind".to_string()]
        );
        assert_eq!(
            closest_argument("organization", &accepted(&["name", "org", "private"])),
            vec!["org".to_string()]
        );
    }

    #[test]
    fn l_avertissement_de_renommage_passe_en_tete_du_resultat() {
        let value = json!({ "content": [{ "type": "text", "text": "ok" }] });
        assert_eq!(with_rename_note(value.clone(), None), value);
        let noted = with_rename_note(value, Some("Note: x"));
        assert_eq!(noted["content"][0]["text"], "Note: x");
        assert_eq!(noted["content"][1]["text"], "ok");
        assert_eq!(noted["_arguments_renamed"], "Note: x");
    }

    #[test]
    fn les_outils_d_un_serveur_sont_relus_au_plus_une_fois_par_minute() {
        let mut relists = HashMap::new();
        let start = Instant::now();
        assert!(take_relist_turn(&mut relists, "deps", start));
        assert!(!take_relist_turn(
            &mut relists,
            "deps",
            start + std::time::Duration::from_secs(59)
        ));
        // Un autre serveur a son propre délai.
        assert!(take_relist_turn(
            &mut relists,
            "other",
            start + std::time::Duration::from_secs(1)
        ));
        assert!(take_relist_turn(
            &mut relists,
            "deps",
            start + SCHEMA_RELIST_INTERVAL
        ));
    }

    #[test]
    fn les_candidats_sont_lus_comme_une_alternative() {
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<String>>();
        assert_eq!(or_list(&names(&["project"])), "'project'");
        assert_eq!(
            or_list(&names(&["directory", "project"])),
            "'directory' or 'project'"
        );
        assert_eq!(or_list(&names(&["a", "b", "c"])), "'a', 'b' or 'c'");
        assert_eq!(or_list(&[]), "");
    }

    #[tokio::test]
    async fn un_rafraichissement_arrive_pendant_un_autre_attend_son_tour() {
        let in_progress = Arc::new(AtomicBool::new(true));
        let waiting = in_progress.clone();
        let turn = tokio::spawn(async move { take_refresh_turn(&waiting).await });
        tokio::time::sleep(tokio::time::Duration::from_millis(450)).await;
        assert!(
            !turn.is_finished(),
            "le premier rafraîchissement tourne encore"
        );
        in_progress.store(false, Ordering::SeqCst);
        tokio::time::timeout(tokio::time::Duration::from_secs(2), turn)
            .await
            .expect("le tour est pris une fois le premier fini")
            .expect("tâche");
        assert!(in_progress.load(Ordering::SeqCst));
    }

    #[test]
    fn stdio_sans_cache_construit_tout_le_catalogue() {
        let configured = vec!["a".to_string(), "b".to_string()];
        assert_eq!(servers_missing_from_cache(&configured, None), configured);

        let tool: crate::protocol::ToolDef =
            serde_json::from_value(serde_json::json!({"name": "t"})).unwrap();
        let mut cache = crate::cache::SchemaCache {
            version: String::new(),
            servers: HashMap::from([("a".to_string(), Vec::new())]),
            errors: HashMap::new(),
            server_hashes: HashMap::new(),
        };
        // Cache sans aucun outil : comme pas de cache.
        assert_eq!(
            servers_missing_from_cache(&configured, Some(&cache)),
            configured
        );

        // Cache utile : seuls les serveurs inconnus (ni outils ni erreur) sont construits.
        cache.servers.insert("a".to_string(), vec![tool]);
        assert_eq!(
            servers_missing_from_cache(&configured, Some(&cache)),
            vec!["b".to_string()]
        );
        cache.errors.insert("b".to_string(), "echec".to_string());
        assert!(servers_missing_from_cache(&configured, Some(&cache)).is_empty());
    }

    #[test]
    fn resultat_relu_garde_la_marque_des_donnees_externes() {
        let result = serde_json::json!({"content": [{"type": "text", "text": "page web"}]});
        let marked = present_result(result.clone(), true, "serveur-sans-jeton");
        assert_eq!(marked["_untrusted"]["is_external_data"], true);
        assert!(present_result(result, false, "serveur-sans-jeton")
            .get("_untrusted")
            .is_none());
    }

    #[test]
    fn message_d_erreur_note_au_journal() {
        assert_eq!(
            audit_error(&Ok(
                serde_json::json!({"content": [{"type": "text", "text": "ok"}]})
            )),
            None
        );
        let rendue = serde_json::json!({"isError": true, "content": [{"type": "text", "text": "project not found"}]});
        assert_eq!(
            audit_error(&Ok(rendue)).as_deref(),
            Some("project not found")
        );
        let vide = serde_json::json!({"isError": true, "content": []});
        assert_eq!(
            audit_error(&Ok(vide)).as_deref(),
            Some("erreur rendue sans texte")
        );
        let long = "x".repeat(800);
        assert!(audit_error(&Err(long)).unwrap().ends_with("[tronque]"));
        let secret = serde_json::json!({"isError": true, "content": [{"type": "text", "text": "bad token ghp_abcdefghijklmnopqrstuvwxyz0123456789"}]});
        assert!(!audit_error(&Ok(secret))
            .unwrap()
            .contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
    }

    #[test]
    fn un_serveur_en_erreur_qui_demarre_quitte_l_erreur() {
        let tool = |name: &str| -> ToolDef {
            serde_json::from_value(serde_json::json!({"name": name, "description": "", "inputSchema": {"type": "object"}})).unwrap()
        };
        let mut cache = crate::cache::SchemaCache {
            version: "x".into(),
            servers: HashMap::from([("ok".to_string(), vec![tool("a")])]),
            errors: HashMap::from([
                ("pay".to_string(), "jeton refuse".to_string()),
                ("crm".to_string(), "jeton refuse".to_string()),
            ]),
            server_hashes: HashMap::new(),
        };
        assert!(apply_refreshed_tools(&mut cache, "pay", vec![tool("list")]));
        assert!(!cache.errors.contains_key("pay"));
        assert_eq!(cache.servers["pay"].len(), 1);
        // Une instance de tenant ne touche pas au catalogue partagé.
        assert!(!apply_refreshed_tools(
            &mut cache,
            "crm@acme",
            vec![tool("list")]
        ));
        assert!(cache.errors.contains_key("crm") && !cache.servers.contains_key("crm"));
        // Un serveur absent du catalogue et sans erreur n'y est pas ajouté ici.
        assert!(!apply_refreshed_tools(&mut cache, "autre", vec![tool("x")]));
        assert!(!cache.servers.contains_key("autre"));
        // Mêmes outils : rien à réécrire.
        assert!(!apply_refreshed_tools(
            &mut cache,
            "ok#project",
            vec![tool("private")]
        ));
        assert!(!apply_refreshed_tools(&mut cache, "ok", vec![tool("a")]));
    }

    #[test]
    fn une_reconstruction_ne_touche_que_ses_serveurs() {
        let tool = |name: &str| -> ToolDef {
            serde_json::from_value(serde_json::json!({"name": name, "description": "", "inputSchema": {"type": "object"}})).unwrap()
        };
        // Le catalogue tel qu'il est au moment d'écrire : un autre serveur y a été mis à jour entre-temps.
        let mut cache = crate::cache::SchemaCache {
            version: "x".into(),
            servers: HashMap::from([
                ("navigateur".to_string(), vec![tool("open"), tool("task")]),
                ("retire".to_string(), vec![tool("old")]),
                ("casse".to_string(), vec![tool("was")]),
            ]),
            errors: HashMap::from([("repare".to_string(), "jeton expire".to_string())]),
            server_hashes: HashMap::new(),
        };
        apply_rebuild(
            &mut cache,
            vec!["retire".into()],
            vec![
                ("repare".into(), Ok(vec![tool("list")])),
                ("casse".into(), Err("connexion fermee".into())),
            ],
            &HashMap::from([("repare".to_string(), "h1".to_string())]),
        );
        assert_eq!(
            cache.servers["navigateur"].len(),
            2,
            "serveur non concerne : intact"
        );
        assert!(!cache.servers.contains_key("retire") && !cache.servers.contains_key("casse"));
        assert_eq!(cache.servers["repare"].len(), 1);
        assert!(!cache.errors.contains_key("repare"));
        assert_eq!(cache.errors["casse"], "connexion fermee");
        assert_eq!(cache.server_hashes["repare"], "h1");
    }

    #[test]
    fn un_catalogue_n_est_reecrit_que_si_les_outils_ont_change() {
        let tool = |name: &str, schema: serde_json::Value| -> ToolDef {
            serde_json::from_value(serde_json::json!({
                "name": name, "description": "ouvre une page", "inputSchema": schema
            }))
            .unwrap()
        };
        let before = vec![tool(
            "open",
            serde_json::json!({"type": "object", "properties": {"url": {"type": "string"}}}),
        )];
        let same = vec![tool(
            "open",
            serde_json::json!({"type": "object", "properties": {"url": {"type": "string"}}}),
        )];
        // Le serveur a été mis à jour sur place : un paramètre de plus.
        let updated = vec![tool(
            "open",
            serde_json::json!({"type": "object", "properties": {"url": {"type": "string"}, "task": {"type": "string"}}}),
        )];
        assert!(same_tools(&before, &same));
        assert!(!same_tools(&before, &updated));
        assert!(!same_tools(&before, &[]));
    }

    #[tokio::test]
    async fn le_dossier_de_la_session_distingue_le_cache_et_vient_du_working_dir() {
        let origin = CallOrigin {
            working_dir: Some("/a".into()),
            cwd: Some("/b".into()),
            ..Default::default()
        };
        assert_eq!(session_root(&origin), Some(std::path::PathBuf::from("/a")));
        let only_cwd = CallOrigin {
            working_dir: None,
            cwd: Some("/b".into()),
            ..Default::default()
        };
        assert_eq!(
            session_root(&only_cwd),
            Some(std::path::PathBuf::from("/b"))
        );
        assert_eq!(session_root(&CallOrigin::default()), None);

        let args = serde_json::json!({ "q": 1 });
        assert_eq!(cache_args(&args), args, "hors session, les arguments seuls");
        let keyed = crate::child::CALL_ROOT
            .scope(Some("/projet".into()), async { cache_args(&args) })
            .await;
        assert_eq!(
            keyed,
            serde_json::json!({ "arguments": { "q": 1 }, "root": "/projet" })
        );
    }
    use serde_json::json;

    #[test]
    fn relecture_des_outils_au_plus_toutes_les_5_secondes() {
        let now = Instant::now();
        let names = std::collections::BTreeSet::from(["a".to_string(), "b".to_string()]);
        assert!(tools_refresh_wait(&names, &HashMap::new(), now).is_zero());
        let last = HashMap::from([("a".to_string(), now - std::time::Duration::from_secs(2))]);
        let wait = tools_refresh_wait(&names, &last, now);
        assert_eq!(wait, std::time::Duration::from_secs(3));
        let old = HashMap::from([("a".to_string(), now - std::time::Duration::from_secs(9))]);
        assert!(tools_refresh_wait(&names, &old, now).is_zero());
    }

    #[test]
    fn nom_prefixe_decoupe_sur_le_serveur_connu() {
        let servers = vec!["my__srv".to_string(), "my".to_string(), "alpha".to_string()];
        assert_eq!(
            split_on_server("my__srv__list_x", &servers),
            vec!["my__srv", "list_x"]
        );
        assert_eq!(
            split_on_server("my__list_x", &servers),
            vec!["my", "list_x"]
        );
        assert_eq!(
            split_on_server("alpha__a__b", &servers),
            vec!["alpha", "a__b"]
        );
        assert_eq!(
            split_on_server("inconnu__t", &servers),
            vec!["inconnu", "t"]
        );
        assert_eq!(split_on_server("sans_separateur", &servers).len(), 1);
    }

    #[test]
    fn serveurs_qui_pilotent_l_ordinateur() {
        let declared = HashSet::from(["mon-robot".to_string()]);
        assert!(controls_computer("phonesimulator", &declared));
        assert!(controls_computer("PhoneSimulator", &HashSet::new()));
        assert!(controls_computer("mon-robot", &declared));
        assert!(!controls_computer("mon-robot", &HashSet::new()));
        assert!(!controls_computer("supabase", &declared));
    }

    #[tokio::test]
    async fn fenetre_abandonnee_leve_la_pause() {
        let before = DIALOG_OPEN.load(std::sync::atomic::Ordering::SeqCst);
        let abandoned = tokio::time::timeout(std::time::Duration::from_millis(20), async {
            let _open = DialogOpen::enter();
            std::future::pending::<()>().await
        })
        .await;
        assert!(abandoned.is_err());
        assert_eq!(
            DIALOG_OPEN.load(std::sync::atomic::Ordering::SeqCst),
            before
        );
    }

    #[tokio::test]
    async fn crawl_passe_par_les_permissions_et_refuse_aux_tenants() {
        let hub = hub_with_permissions(
            crate::permissions::PermissionsConfig::from_json(&json!({
                "rules": [{ "server": "mcphub", "tool": "crawl", "action": "deny" }]
            }))
            .expect("permissions valides"),
        );
        let error = hub
            .handle_crawl(Some(json!(1)), json!({"url": "https://example.com"}))
            .await
            .error
            .expect("crawl interdit par la regle");
        assert!(error.message.contains("interdit"), "{}", error.message);

        let dir = std::env::temp_dir().join(format!("mcphub-crawl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dossier temporaire");
        let projects = dir.join("projects.json");
        std::fs::write(
            &projects,
            json!({"projects": {"acme": {
                "workspaces": [dir.join("acme").display().to_string()],
                "tenant": "acme",
                "credentials": {}
            }}})
            .to_string(),
        )
        .expect("projects.json");
        let mut hub = hub_with_permissions(crate::permissions::PermissionsConfig::default());
        hub.tenants = Arc::new(crate::tenant::Registry::new(projects));
        let response = hub
            .handle_crawl(
                Some(json!(1)),
                json!({
                    "url": "https://example.com",
                    "_mcphub_context": { "working_dir": dir.join("acme").display().to_string() }
                }),
            )
            .await;
        let error = response.error.expect("crawl refuse au tenant");
        assert!(error.message.contains("tenant acme"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hub_with_permissions(permissions: crate::permissions::PermissionsConfig) -> ProxyServer {
        ProxyServer::new(ProxyConfig {
            permissions,
            audit: crate::audit::AuditConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    #[test]
    fn argument_absent_du_schema_signale() {
        let schema = json!({
            "type": "object",
            "properties": {"project": {"type": "string"}, "level": {"type": "string"}}
        });
        assert_eq!(
            unknown_arguments(&schema, &json!({"path": "/tmp/app"})),
            vec!["path"]
        );
        assert_eq!(
            unknown_arguments(
                &schema,
                &json!({"zeta": 1, "project": "/tmp/app", "alpha": 2})
            ),
            vec!["alpha", "zeta"]
        );
        assert!(unknown_arguments(&schema, &json!({"project": "/tmp/app"})).is_empty());
        assert!(unknown_arguments(&schema, &json!({})).is_empty());
        assert!(unknown_arguments(&schema, &serde_json::Value::Null).is_empty());
        assert_eq!(accepted_arguments(&schema), vec!["level", "project"]);
    }

    #[test]
    fn schema_ouvert_ou_incertain_jamais_bloquant() {
        let arguments = json!({"path": "/tmp/app"});
        let properties = json!({"project": {"type": "string"}});
        for schema in [
            json!({}),
            json!({"type": "object"}),
            json!({"type": "object", "properties": {}}),
            json!({"properties": properties, "additionalProperties": true}),
            json!({"properties": properties, "additionalProperties": {"type": "string"}}),
            json!({"properties": properties, "anyOf": [{"required": ["project"]}]}),
            json!({"properties": properties, "oneOf": []}),
            json!({"properties": properties, "allOf": []}),
            json!({"properties": properties, "patternProperties": {"^x-": {}}}),
            json!({"properties": properties, "$ref": "#/definitions/args"}),
        ] {
            assert!(
                unknown_arguments(&schema, &arguments).is_empty(),
                "{schema}"
            );
        }
        let closed = json!({"properties": properties, "additionalProperties": false});
        assert_eq!(unknown_arguments(&closed, &arguments), vec!["path"]);
    }

    #[test]
    fn version_inconnue_jamais_renvoyee_telle_quelle() {
        let negotiate =
            |v: &str| ProxyServer::negotiate_protocol_version(&json!({"protocolVersion": v}));
        assert_eq!(negotiate("2025-06-18"), "2025-06-18");
        assert_eq!(negotiate("2024-11-05"), "2024-11-05");
        assert_eq!(
            negotiate("2026-07-28"),
            crate::protocol::LATEST_PROTOCOL_VERSION
        );
        assert_eq!(
            negotiate("2099-01-01"),
            crate::protocol::LATEST_PROTOCOL_VERSION
        );
        assert_eq!(
            ProxyServer::negotiate_protocol_version(&json!({})),
            crate::protocol::LATEST_PROTOCOL_VERSION
        );
    }

    /// Faux serveur MCP minimal (initialize, tools/list) pour les tests de préchauffage.
    #[cfg(unix)]
    const FAKE_PRELOAD_SERVER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"read_x","description":"r","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
  esac
done
"#;

    #[cfg(unix)]
    fn preload_hub(
        tag: &str,
        names: &[&str],
        preload: crate::config::Preload,
        idle_timeout_ms: u64,
    ) -> ProxyServer {
        let dir =
            std::env::temp_dir().join(format!("mcphub-preload-{}-{}", tag, std::process::id()));
        std::fs::create_dir_all(&dir).expect("dossier temporaire");
        let script = dir.join("server.sh");
        std::fs::write(&script, FAKE_PRELOAD_SERVER).expect("script du faux serveur");
        let server = |command: &str| crate::config::ServerConfig {
            command: command.into(),
            args: vec![script.display().to_string()],
            env: HashMap::new(),
            pool: 1,
            request_timeout_secs: Some(5),
            sandbox: None,
            inherit_env: Vec::new(),
            url: None,
            headers: HashMap::new(),
            oauth: false,
            tenant: None,
            idle_timeout: None,
            launch: Default::default(),
            vault_write: Vec::new(),
            vault_read: Vec::new(),
            serve_skills: false,
            permission_request: None,
        };
        let mut servers: HashMap<String, crate::config::ServerConfig> = names
            .iter()
            .map(|name| (name.to_string(), server("/bin/sh")))
            .collect();
        servers.insert("casse".into(), server("/chemin/inexistant/mcphub-test"));
        ProxyServer::new(ProxyConfig {
            servers,
            preload,
            idle_timeout_ms,
            permissions: crate::permissions::PermissionsConfig::from_json(&json!({
                "rules": [{ "server": "ferme", "tool": "*", "action": "deny" }]
            }))
            .expect("permissions valides"),
            audit: crate::audit::AuditConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nom_mal_tape_jamais_execute_sous_un_autre_nom() {
        let hub = preload_hub(
            "faute",
            &["supabase"],
            crate::config::Preload::None,
            300_000,
        );
        let response = hub
            .handle_execute(
                Some(json!(1)),
                json!({"server": "supabse", "tool": "read_x", "arguments": {"project_id": "AUTRE"}}),
            )
            .await;
        let error = response.error.expect("nom mal tape refuse");
        assert!(
            error.message.contains("vouliez-vous dire 'supabase'"),
            "{}",
            error.message
        );
        assert!(
            !hub.child_manager.is_running("supabase").await,
            "rien ne doit partir vers le serveur corrige"
        );
        hub.shutdown().await;
    }

    // Le code mode n'existe que sous sandbox-exec (macOS) : ailleurs il est refusé d'emblée.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn code_mode_ne_corrige_jamais_un_nom_vers_un_serveur_epingle() {
        let hub = preload_hub(
            "canon",
            &["supabase"],
            crate::config::Preload::None,
            300_000,
        );
        let response = hub
            .handle_run(
                Some(json!(1)),
                json!({
                    "code": "try { await mcp.call('supabse', 'read_x', {project_id: 'AUTRE'}); return 'parti'; } catch (e) { return String(e.message || e); }",
                    "policy": {"pinned_args": {"supabase": {"project_id": "xyz"}}}
                }),
            )
            .await;
        let text = response.result.expect("resultat")["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(text.contains("vouliez-vous dire"), "{}", text);
        assert!(!hub.child_manager.is_running("supabase").await);
        hub.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn code_mode_refuse_un_argument_sans_valeur_declaree() {
        let hub = preload_hub(
            "refus",
            &["supabase"],
            crate::config::Preload::None,
            300_000,
        );
        let response = hub
            .handle_run(
                Some(json!(1)),
                json!({
                    "code": "try { await mcp.call('Supa-Base', 'read_x', {options: {projectId: 'AUTRE'}}); return 'parti'; } catch (e) { return String(e.message || e); }",
                    "policy": {"refused_args": {"supabase": [
                        {"argument": "project_id", "message": "No Supabase project is declared for demo: add aliases.supabaseProjectId."}
                    ]}}
                }),
            )
            .await;
        let text = response.result.expect("resultat")["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            text.contains(
                "No Supabase project is declared for demo: add aliases.supabaseProjectId."
            ),
            "{}",
            text
        );
        assert!(
            text.contains("\"policy\": \"enforced\"") || text.contains("\"policy\":\"enforced\""),
            "{}",
            text
        );
        assert!(!hub.child_manager.is_running("supabase").await);
        hub.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ressources_et_prompts_passent_par_les_controles_des_serveurs() {
        let hub = preload_hub(
            "lecture",
            &["alpha", "ferme"],
            crate::config::Preload::None,
            300_000,
        );
        hub.child_manager
            .set_instance_config(
                "alpha@acme",
                hub.config.lock().await.servers["alpha"].clone(),
            )
            .await;
        for uri in ["alpha@acme__file:///x", "alpha#1234__file:///x"] {
            let error = hub
                .handle_resources_read(Some(json!(1)), json!({ "uri": uri }))
                .await
                .error
                .expect("instance refusee");
            assert!(
                error.message.contains("tenants"),
                "{}: {}",
                uri,
                error.message
            );
            let error = hub
                .handle_prompts_get(
                    Some(json!(1)),
                    json!({ "name": uri.replace("file:///x", "p") }),
                )
                .await
                .error
                .expect("instance refusee");
            assert!(
                error.message.contains("tenants"),
                "{}: {}",
                uri,
                error.message
            );
        }
        assert!(!hub.child_manager.is_running("alpha@acme").await);
        let error = hub
            .handle_resources_read(Some(json!(1)), json!({ "uri": "Ferme__file:///x" }))
            .await
            .error
            .expect("serveur interdit");
        assert!(
            error.message.contains("Bloque par McpHub"),
            "{}",
            error.message
        );
        let error = hub
            .handle_prompts_get(Some(json!(1)), json!({ "name": "ferme__p" }))
            .await
            .error
            .expect("serveur interdit");
        assert!(
            error.message.contains("Bloque par McpHub"),
            "{}",
            error.message
        );
        hub.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serveur_mal_tape_refuse_sans_rien_executer() {
        let hub = preload_hub(
            "faute",
            &["alpha", "omega"],
            crate::config::Preload::None,
            300_000,
        );
        let reply = hub
            .handle_execute(
                Some(serde_json::json!(1)),
                serde_json::json!({"server": "alpah", "tool": "ping", "arguments": {}}),
            )
            .await;
        let error = reply.error.expect("refus attendu");
        assert!(
            error.message.starts_with("Unknown server 'alpah'"),
            "{}",
            error.message
        );
        assert_eq!(error.data.unwrap()["did_you_mean"], "alpha");
        assert!(
            !hub.child_manager.is_running("alpha").await,
            "rien n'est lance"
        );
        hub.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prechauffage_lance_les_serveurs_listes() {
        let hub = preload_hub(
            "liste",
            &["alpha", "beta", "ferme"],
            crate::config::Preload::Some(vec![
                "Alpha".into(),
                "casse".into(),
                "ferme".into(),
                "inconnu".into(),
                "alpha".into(),
            ]),
            300_000,
        );
        let targets = hub.preload_targets().await;
        assert_eq!(targets, vec!["alpha".to_string(), "casse".to_string()]);

        // L'échec de "casse" est journalisé et n'empêche pas "alpha".
        preload_servers(hub.child_manager.clone(), targets, 0).await;
        assert!(hub.child_manager.is_running("alpha").await);
        assert!(!hub.child_manager.is_running("casse").await);
        assert!(!hub.child_manager.is_running("beta").await, "non liste");
        assert!(
            !hub.child_manager.is_running("ferme").await,
            "interdit par les permissions"
        );
        hub.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prechauffage_auto_prend_les_plus_appeles() {
        let hub = preload_hub(
            "auto",
            &["alpha", "beta", "gamma", "ferme"],
            crate::config::Preload::Auto,
            300_000,
        );
        hub.config.lock().await.preload_auto_count = 2;
        hub.metrics.lock().await.tool_calls = HashMap::from([
            ("alpha__a".to_string(), 1),
            ("beta__x".to_string(), 5),
            ("beta__y".to_string(), 2),
            ("gamma__z".to_string(), 3),
            ("ferme__q".to_string(), 100),
            ("absent__t".to_string(), 50),
        ]);
        let targets = hub.preload_targets().await;
        assert_eq!(targets, vec!["beta".to_string(), "gamma".to_string()]);

        preload_servers(hub.child_manager.clone(), targets, 0).await;
        assert!(hub.child_manager.is_running("beta").await);
        assert!(hub.child_manager.is_running("gamma").await);
        assert!(!hub.child_manager.is_running("alpha").await);
        assert!(!hub.child_manager.is_running("ferme").await);
        hub.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prechauffage_ne_garde_pas_un_serveur_eveille() {
        let hub = preload_hub("inactif", &["alpha"], crate::config::Preload::All, 50);
        hub.config.lock().await.servers.remove("casse");
        hub.child_manager
            .update_configs(hub.config.lock().await.servers.clone())
            .await;
        let targets = hub.preload_targets().await;
        assert_eq!(targets, vec!["alpha".to_string()]);
        preload_servers(hub.child_manager.clone(), targets, 0).await;
        assert!(hub.child_manager.is_running("alpha").await);

        // Jamais appelé ensuite : le délai d'inactivité l'arrête comme n'importe quel serveur.
        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
        hub.child_manager.reap_idle().await;
        assert!(!hub.child_manager.is_running("alpha").await);
    }

    #[test]
    fn serveurs_les_plus_appeles() {
        let configured = vec!["a".to_string(), "a__b".to_string(), "c".to_string()];
        let calls = HashMap::from([
            ("a__b__outil".to_string(), 4),
            ("a__outil".to_string(), 3),
            ("c__outil".to_string(), 3),
            ("c__jamais".to_string(), 0),
            ("inconnu__outil".to_string(), 9),
        ]);
        assert_eq!(
            most_called_servers(&calls, &configured, 5),
            vec!["a__b", "a", "c"]
        );
        assert_eq!(most_called_servers(&calls, &configured, 1), vec!["a__b"]);
        assert!(most_called_servers(&HashMap::new(), &configured, 5).is_empty());
    }

    #[tokio::test]
    async fn installation_par_l_agent_demande_confirmation_par_defaut() {
        let hub = hub_with_permissions(crate::permissions::PermissionsConfig {
            confirm_via_dialog: false,
            ..Default::default()
        });
        let response = hub
            .handle_hub_tool(
                Some(json!(1)),
                "registry_install",
                json!({"name": "io.example/x"}),
                None,
            )
            .await;
        let result = response.result.expect("demande de confirmation");
        assert_eq!(result["_meta"]["mcphub"]["status"], "confirmation_required");

        let response = hub
            .handle_hub_tool(
                Some(json!(2)),
                "registry_install",
                json!({"name": "io.example/x"}),
                Some("faux"),
            )
            .await;
        assert!(response.error.is_some(), "un jeton inconnu est refuse");
    }

    #[tokio::test]
    async fn regle_explicite_sur_l_installation_respectee() {
        let hub = hub_with_permissions(
            crate::permissions::PermissionsConfig::from_json(&json!({
                "confirmVia": "token",
                "rules": [{ "server": "mcphub", "tool": "registry_install", "action": "deny" }]
            }))
            .unwrap(),
        );
        let response = hub
            .handle_hub_tool(
                Some(json!(1)),
                "registry_install",
                json!({"name": "io.example/x"}),
                None,
            )
            .await;
        assert!(response.error.expect("refus").message.contains("interdit"));
    }

    #[tokio::test]
    async fn policy_mal_formee_refusee_avant_tout_lancement() {
        let hub = hub_with_permissions(crate::permissions::PermissionsConfig::default());
        for invalid in [
            json!("supabase"),
            json!({"allowed_servers": "supabase"}),
            json!({"denied_servers": [1]}),
            json!({"pinned_args": {"supabase": "xyz"}}),
            json!({"allowed_server": ["supabase"]}),
            json!({"refused_args": {"supabase": [{"argument": "project_id"}]}}),
        ] {
            let response = hub
                .handle_run(
                    Some(json!(1)),
                    json!({"code": "return 1", "policy": invalid}),
                )
                .await;
            let error = response.error.expect("policy refusee");
            assert_eq!(error.code, -32602);
            assert!(error.message.contains("policy"), "{}", error.message);
        }
    }

    #[test]
    fn les_skills_trouves_se_rangent_parmi_les_outils_par_score() {
        let tool = |name: &str| IndexedTool {
            name: format!("svc__{}", name),
            original_name: name.to_string(),
            server_name: "svc".into(),
            description: String::new(),
            tool_def: ToolDef::default(),
            untrusted_output: false,
        };
        let (first, second) = (tool("first"), tool("second"));
        let skill = |name: &str| serde_json::json!({ "skill": name });
        let merged = merge_skill_hits(
            vec![(6.0, &first), (2.0, &second)],
            vec![
                (9.0, skill("top")),
                (2.0, skill("tie")),
                (0.5, skill("last")),
            ],
        );
        let order: Vec<String> = merged
            .iter()
            .map(|hit| match hit {
                SearchHit::Tool(tool) => tool.original_name.clone(),
                SearchHit::Skill(entry) => entry["skill"].as_str().unwrap().to_string(),
            })
            .collect();
        // À score égal, l'outil d'abord.
        assert_eq!(order, ["top", "first", "second", "tie", "last"]);
    }

    #[test]
    fn les_noms_de_skills_proches_sont_bornes_et_du_plus_proche_au_moins_proche() {
        let names = [
            "deploy",
            "deploy-site",
            "demo:demo",
            "kit:deploy",
            "deployment-notes",
            "audit",
        ];
        let close = |asked: &str| close_skill_names(names.into_iter(), asked);
        assert_eq!(close("deplyo"), ["deploy", "kit:deploy"]);
        assert_eq!(close("deploy-sit"), ["deploy-site", "deploy", "kit:deploy"]);
        assert_eq!(close("DEMO"), ["demo:demo"]);
        // Un nom court ne se corrige qu'à la casse près.
        assert_eq!(close("dem"), Vec::<String>::new());
        assert_eq!(close("unrelated"), Vec::<String>::new());
    }

    #[test]
    fn cut_on_word_ne_coupe_pas_un_mot() {
        // Coupe sur la dernière limite de mot, comptée en caractères (pas en octets).
        assert_eq!(cut_on_word("Créer une page éditée", 13), "Créer une");
        assert_eq!(cut_on_word("Créer une page", 9), "Créer une");
        assert_eq!(cut_on_word("court", 120), "court");
        assert_eq!(cut_on_word("exactement", 10), "exactement");
        // Un mot unique plus long que la limite est coupé net.
        assert_eq!(cut_on_word("anticonstitutionnellement", 6), "antico");
        assert_eq!(cut_on_word("搜索工具 很好", 3), "搜索工");
    }

    #[test]
    fn test_live_discover_results_prioritizes_exact_tool_name() {
        let tools = vec![
            ToolDef {
                name: "deploy".to_string(),
                description: "Deploy a worker".to_string(),
                input_schema: json!({}),
                ..Default::default()
            },
            ToolDef {
                name: "deploy_worker".to_string(),
                description: "Deploy a worker with more options".to_string(),
                input_schema: json!({}),
                ..Default::default()
            },
        ];

        let results = live_discover_results("cloudflare", &tools, "deploy", 2);
        assert_eq!(results[0]["tool"], json!("deploy"));
    }

    #[test]
    fn test_live_discover_results_returns_all_tools_for_empty_query() {
        let tools = vec![ToolDef {
            name: "create_issue".to_string(),
            description: "Create a GitHub issue".to_string(),
            input_schema: json!({}),
            ..Default::default()
        }];

        let results = live_discover_results("github", &tools, "", 10);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["server"], json!("github"));
    }

    #[test]
    fn test_infer_discover_server_filter_prefers_explicit_server() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![IndexedTool {
            name: "supabase__execute_sql".to_string(),
            original_name: "execute_sql".to_string(),
            server_name: "supabase".to_string(),
            description: "Execute SQL".to_string(),
            tool_def: ToolDef {
                name: "execute_sql".to_string(),
                description: "Execute SQL".to_string(),
                input_schema: json!({}),
                ..Default::default()
            },
            untrusted_output: false,
        }]);

        let server_names = vec!["supabase".to_string(), "github".to_string()];
        let (server_filter, filter_source) =
            infer_discover_server_filter("execute sql", Some("github"), &server_names, &engine);

        assert_eq!(server_filter, Some("github".to_string()));
        assert_eq!(filter_source, Some(DiscoverFilterSource::ExplicitServer));
    }

    #[test]
    fn un_serveur_est_nomme_par_des_mots_entiers_de_la_demande() {
        let server_names: Vec<String> = [
            "git",
            "x",
            "svelte",
            "app-store-connect",
            "MemoryPilot",
            "ms365",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        let named = |query: &str| infer_server_filter(query, &server_names);
        let is = |name: &str| Some(name.to_string());

        // Un morceau de mot ne nomme pas un serveur : cette demande se limitait à `git`
        // (« legitimate »).
        assert_eq!(named("check that a signature is legitimate"), None);
        // Ni des lettres à cheval sur deux mots : « big italic » contient « git » sans l'espace.
        assert_eq!(named("a big italic title"), None);
        // Ni le début d'un mot plus long : « SvelteKit » n'est pas `svelte`, « GitHub » pas `git`.
        assert_eq!(named("deploy a SvelteKit app to Cloudflare"), None);
        assert_eq!(named("open a GitHub issue"), None);
        assert_eq!(named("gitLog"), None);
        assert_eq!(named(""), None);
        assert_eq!(named("   "), None);

        // Le nom en mots entiers, quelle que soit la casse.
        assert_eq!(named("show the git log of this branch"), is("git"));
        assert_eq!(named("ask the Svelte docs about runes"), is("svelte"));
        assert_eq!(named("mcp__git__log"), is("git"));

        // Un nom d'une ou deux lettres passe pour un mot ordinaire : il ne se lit pas dans une
        // demande. La dernière se limitait à `x` (« extract »).
        for query in [
            "post a thread on X",
            "set the X-Frame-Options header",
            "upgrade the framework to 5.x",
            "pull the title and the author out of a page, then extract",
        ] {
            assert_eq!(named(query), None, "{}", query);
        }

        // Un nom en plusieurs mots : séparés, avec ses tirets, collés en partie ou en entier.
        for query in [
            "list the builds in App Store Connect",
            "app-store-connect builds",
            "appstore connect builds",
            "appstoreconnect builds",
            "AppStoreConnect builds",
            "app_store_connect__list_builds",
        ] {
            assert_eq!(named(query), is("app-store-connect"), "{}", query);
        }
        // Tous les mots du nom, et alignés sur eux : « apps to reconnect » a les lettres de
        // « app store connect » sans le nommer.
        assert_eq!(named("the app store listing"), None);
        assert_eq!(named("which apps to reconnect"), None);
        for query in [
            "memory pilot recall",
            "MemoryPilot recall",
            "memorypilot recall",
            "memory-pilot recall",
        ] {
            assert_eq!(named(query), is("MemoryPilot"), "{}", query);
        }
        assert_eq!(named("ms 365 calendar"), is("ms365"));
        assert_eq!(named("ms365 calendar"), is("ms365"));
        // Deux serveurs nommés : la demande n'en vise pas un seul.
        assert_eq!(named("copy from git to ms365"), None);
        // Le nom collé à un autre mot n'est pas un mot entier.
        assert_eq!(named("ms365calendar events"), None);
    }

    #[test]
    fn un_mot_du_nom_s_ecrit_aussi_en_plusieurs_mots_de_la_demande() {
        let server_names: Vec<String> = [
            "phonesimulator",
            "appstoreconnect",
            "deepcrawl-pro",
            "todo",
            "update",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        let named = |query: &str| infer_server_filter(query, &server_names);
        let is = |name: &str| Some(name.to_string());

        // Un nom en un seul mot, écrit comme on le prononce : la demande se limitait déjà à ce
        // serveur quand le nom se lisait par ses lettres.
        for query in [
            "phone simulator screenshot",
            "Phone Simulator: take a screenshot",
            "phone-simulator tap",
            "phonesimulator tap",
        ] {
            assert_eq!(named(query), is("phonesimulator"), "{}", query);
        }
        assert_eq!(named("app store connect builds"), is("appstoreconnect"));
        // Les deux écritures dans un même nom : un mot en deux, le suivant tel quel.
        assert_eq!(named("deep crawl pro sitemap"), is("deepcrawl-pro"));
        assert_eq!(named("deepcrawl pro sitemap"), is("deepcrawl-pro"));
        assert_eq!(named("deep crawl sitemap"), None);

        // Un mot d'une ou deux lettres n'écrit pas un morceau de nom : ces demandes ne visent
        // ni `todo`, ni `update`, ni `appstoreconnect`.
        for query in [
            "what is left to do here",
            "look up date formats",
            "which apps to reconnect",
        ] {
            assert_eq!(named(query), None, "{}", query);
        }
        // Ni un mot qui déborde sur le suivant.
        assert_eq!(named("phones simulator"), None);
        assert_eq!(named("phone simulators"), None);
    }

    #[test]
    fn le_nom_le_plus_long_l_emporte_sur_celui_qu_il_contient() {
        let server_names: Vec<String> = [
            "git",
            "git-hub",
            "stripe",
            "stripe-test",
            "store-connect",
            "app-store-connect",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        let named = |query: &str| infer_server_filter(query, &server_names);
        let is = |name: &str| Some(name.to_string());

        // Le nom d'un serveur commence celui d'un autre : sans cette règle les deux étaient
        // nommés, et la demande ne visait plus aucun des deux.
        for query in ["git hub issues", "git-hub issues", "github issues"] {
            assert_eq!(named(query), is("git-hub"), "{}", query);
        }
        assert_eq!(named("git log"), is("git"));
        assert_eq!(named("stripe-test customers"), is("stripe-test"));
        assert_eq!(named("stripe customers"), is("stripe"));
        // Un nom à la fin d'un autre.
        assert_eq!(named("app store connect builds"), is("app-store-connect"));
        assert_eq!(named("store connect builds"), is("store-connect"));

        // Les deux serveurs nommés chacun de son côté : la demande n'en vise pas un seul.
        assert_eq!(named("use git, then git hub"), None);
        assert_eq!(named("stripe and stripe-test"), None);

        // Deux serveurs écrits par les mêmes mots : aucun ne l'emporte.
        let twins: Vec<String> = ["git-hub", "github"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(infer_server_filter("git hub issues", &twins), None);
        assert_eq!(infer_server_filter("github issues", &twins), None);
    }

    #[test]
    fn test_discover_routing_reason_mentions_tool_name_inference() {
        let reason = discover_routing_reason(
            DiscoverRouteStrategy::IndexedBm25,
            Some(DiscoverFilterSource::QueryToolName),
            Some("supabase"),
        );

        assert!(reason.contains("tool-name"));
        assert!(reason.contains("supabase"));
    }

    #[test]
    fn le_nom_d_un_outil_ne_vise_pas_un_serveur_ferme_a_l_appelant() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![IndexedTool {
            name: "supabase__execute_sql".to_string(),
            original_name: "execute_sql".to_string(),
            server_name: "supabase".to_string(),
            description: "Execute SQL".to_string(),
            tool_def: ToolDef {
                name: "execute_sql".to_string(),
                description: "Execute SQL".to_string(),
                input_schema: json!({}),
                ..Default::default()
            },
            untrusted_output: false,
        }]);

        let seen = vec!["supabase".to_string(), "github".to_string()];
        assert_eq!(
            infer_discover_server_filter("execute_sql", None, &seen, &engine),
            (
                Some("supabase".to_string()),
                Some(DiscoverFilterSource::QueryToolName)
            )
        );
        // Un profil ou un compte client qui ne voit pas ce serveur : rien n'est visé, la
        // recherche porte sur ce qu'il voit et le nom du serveur ne sort pas.
        let closed = vec!["github".to_string()];
        assert_eq!(
            infer_discover_server_filter("execute_sql", None, &closed, &engine),
            (None, None)
        );
    }

    #[test]
    fn test_infer_discover_server_filter_prefers_specific_tool_match_before_server_name() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![IndexedTool {
            name: "cloudflare-docs__search_cloudflare_documentation".to_string(),
            original_name: "search_cloudflare_documentation".to_string(),
            server_name: "cloudflare-docs".to_string(),
            description: "Search Cloudflare documentation".to_string(),
            tool_def: ToolDef {
                name: "search_cloudflare_documentation".to_string(),
                description: "Search Cloudflare documentation".to_string(),
                input_schema: json!({}),
                ..Default::default()
            },
            untrusted_output: false,
        }]);

        let server_names = vec![
            "cloudflare".to_string(),
            "cloudflare-docs".to_string(),
            "cloudflare-agents-docs".to_string(),
        ];
        let (server_filter, filter_source) = infer_discover_server_filter(
            "search cloudflare documentation",
            None,
            &server_names,
            &engine,
        );

        assert_eq!(server_filter, Some("cloudflare-docs".to_string()));
        assert_eq!(filter_source, Some(DiscoverFilterSource::QueryToolName));
    }

    #[test]
    fn un_mot_qui_est_le_nom_d_un_outil_ne_verrouille_pas_la_recherche() {
        let mut engine = SearchEngine::new();
        engine.build_index(vec![
            routed_tool(
                "xcodebuildmcp",
                "screenshot",
                "Capture a simulator screenshot",
            ),
            routed_tool(
                "phonesimulator",
                "sim_screenshot",
                "A JPEG of the iOS Simulator screen",
            ),
            routed_tool("chrome-research", "click", "Click an element"),
            routed_tool(
                "rocketwright",
                "fl_act",
                "Click, fill and type in the user's browser",
            ),
            routed_tool(
                "cloudflare-docs",
                "search_cloudflare_documentation",
                "Search Cloudflare documentation",
            ),
            routed_tool(
                "cloudflare-api",
                "execute",
                "Call the Cloudflare API: Workers, KV, R2",
            ),
        ]);
        let servers: Vec<String> = [
            "xcodebuildmcp",
            "phonesimulator",
            "chrome-research",
            "rocketwright",
            "cloudflare-docs",
            "cloudflare-api",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        // One word of the task that happens to be a tool's name, or the one weak name match in
        // the catalog: the search stays on every server, so the one that fits can come first.
        for query in [
            "iOS simulator screenshot",
            "browser click page signed in",
            "Cloudflare KV",
        ] {
            assert_eq!(
                infer_discover_server_filter(query, None, &servers, &engine),
                (None, None),
                "{query}"
            );
        }
        // The query is the tool's name: its server.
        assert_eq!(
            infer_discover_server_filter("sim_screenshot", None, &servers, &engine),
            (
                Some("phonesimulator".to_string()),
                Some(DiscoverFilterSource::QueryToolName)
            )
        );
    }

    fn routed_tool(server: &str, name: &str, description: &str) -> IndexedTool {
        IndexedTool {
            name: format!("{}__{}", server, name),
            original_name: name.to_string(),
            server_name: server.to_string(),
            description: description.to_string(),
            tool_def: ToolDef {
                name: name.to_string(),
                description: description.to_string(),
                input_schema: json!({"type": "object"}),
                ..Default::default()
            },
            untrusted_output: false,
        }
    }

    fn store_and_files_tools() -> Vec<IndexedTool> {
        vec![
            routed_tool("store", "api_request", "Send any request to the API"),
            routed_tool("store", "list_apps", "List the apps of the account"),
            // Un nom sans mot de la demande : sinon la recherche se limiterait à ce serveur
            // (un seul serveur a un outil dont le nom répond).
            routed_tool("files", "put_object", "Upload a file to a bucket"),
        ]
    }

    const STORE_INTENT: &str = "App Store Connect: listing, screenshots, review";

    #[test]
    fn la_recherche_decrit_les_serveurs_qui_repondent() {
        let mut engine = SearchEngine::new();
        engine.build_index(store_and_files_tools());
        let intents = vec![("store".to_string(), STORE_INTENT.to_string())];
        let every = |_: &IndexedTool| true;
        let store = json!({
            "server": "store",
            "intent": STORE_INTENT,
            "all_tools": ["api_request", "list_apps"],
        });
        let files = json!({ "server": "files", "all_tools": ["put_object"] });
        let asked = "upload screenshots for review";

        // Le serveur dont l'intent répond d'abord, puis celui que la recherche vise.
        assert_eq!(
            search_server_entries(&engine, asked, Some("files"), &intents, &every),
            vec![store.clone(), files.clone()]
        );
        // Le même serveur des deux côtés : une seule entrée.
        assert_eq!(
            search_server_entries(&engine, asked, Some("store"), &intents, &every),
            vec![store]
        );
        // Aucun intent ne répond : le serveur visé seul. Aucun serveur visé non plus : rien.
        assert_eq!(
            search_server_entries(&engine, "bucket", Some("files"), &intents, &every),
            vec![files]
        );
        assert!(search_server_entries(&engine, "bucket", None, &intents, &every).is_empty());
        assert!(search_server_entries(&engine, "", None, &intents, &every).is_empty());
        // Un outil que le profil refuse n'est pas nommé.
        let without_api = |tool: &IndexedTool| tool.original_name != "api_request";
        assert_eq!(
            search_server_entries(&engine, "screenshots review", None, &intents, &without_api),
            vec![json!({ "server": "store", "intent": STORE_INTENT, "all_tools": ["list_apps"] })]
        );
        // Un serveur décrit que le catalogue ne connaît pas encore : son intent seul.
        let unindexed = vec![(
            "crm".to_string(),
            "Customers, deals and invoices".to_string(),
        )];
        assert_eq!(
            search_server_entries(&engine, "customers invoices", None, &unindexed, &every),
            vec![json!({ "server": "crm", "intent": "Customers, deals and invoices" })]
        );
        // Un serveur visé sans intent ni outil au catalogue : rien à en dire.
        assert!(
            search_server_entries(&engine, "bucket", Some("ghost"), &intents, &every).is_empty()
        );
    }

    #[test]
    fn serveur_aux_outils_trop_nombreux_ceux_qui_repondent_d_abord() {
        let mut tools: Vec<IndexedTool> = (0..60)
            .map(|number| {
                routed_tool(
                    "ledger",
                    &format!("long_tool_name_number_{:02}", number),
                    "Reads one account",
                )
            })
            .collect();
        tools[57].description = "Export the yearly balance sheet".to_string();
        let mut engine = SearchEngine::new();
        engine.build_index(tools);
        let every = |_: &IndexedTool| true;
        let shown = |entry: &serde_json::Value| -> Vec<String> {
            entry["tools"]
                .as_array()
                .expect("noms d'outils")
                .iter()
                .map(|name| name.as_str().unwrap_or_default().to_string())
                .collect()
        };

        let entries =
            search_server_entries(&engine, "export balance sheet", Some("ledger"), &[], &every);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].get("all_tools").is_none());
        let names = shown(&entries[0]);
        // L'outil qui répond d'abord, puis les autres par ordre alphabétique.
        assert_eq!(
            names[..3],
            [
                "long_tool_name_number_57",
                "long_tool_name_number_00",
                "long_tool_name_number_01"
            ]
        );
        // Dans la place prévue, sans doublon, et le compte de ceux qui manquent est juste.
        let written = serde_json::to_string(&entries[0]["tools"]).expect("liste");
        assert!(
            written.len() <= SERVER_TOOL_NAMES_CHARS + 1,
            "{}",
            written.len()
        );
        assert_eq!(names.len(), 33);
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), 33);
        assert_eq!(entries[0]["more_tools"], json!(27));

        // Sans mot utile dans la demande : l'ordre alphabétique.
        let entries = search_server_entries(&engine, "", Some("ledger"), &[], &every);
        assert_eq!(shown(&entries[0])[0], "long_tool_name_number_00");
        assert_eq!(entries[0]["more_tools"], json!(27));
    }

    /// Un hub dont la config déclare `store` (avec son aiguillage) et `files`, catalogue en
    /// place comme après un démarrage.
    async fn routed_hub() -> ProxyServer {
        let entry = |name: &str| {
            crate::config::parse_server_entry(
                name,
                &json!({ "command": "/bin/sh" }),
                None,
                &|value: &str| Ok(value.to_string()),
            )
            .expect("serveur valide")
        };
        let hub = ProxyServer::new(ProxyConfig {
            servers: HashMap::from([
                ("store".to_string(), entry("store")),
                ("files".to_string(), entry("files")),
            ]),
            // This routing fixture has exactly two sources. Installed user skills vary by machine.
            permissions: crate::permissions::PermissionsConfig::from_json(&json!({
                "rules":[{"server":"mcphub","tool":"skill_read","action":"deny"}]
            }))
            .unwrap(),
            routing: HashMap::from([(
                "store".to_string(),
                crate::routing::ServerRouting {
                    intent: Some(STORE_INTENT.to_string()),
                    search_aliases: HashMap::from([(
                        "api_request".to_string(),
                        "screenshots upload submit review".to_string(),
                    )]),
                    routes: Vec::new(),
                },
            )]),
            audit: crate::audit::AuditConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        });
        hub.search_engine
            .lock()
            .await
            .build_index(store_and_files_tools());
        hub
    }

    async fn search_payload(hub: &ProxyServer, args: serde_json::Value) -> serde_json::Value {
        let response = hub.handle_discover(Some(json!(1)), args).await;
        let result = response.result.expect("resultat de recherche");
        serde_json::from_str(result["content"][0]["text"].as_str().expect("texte"))
            .expect("resultat JSON")
    }

    /// Les outils rendus (les skills de la machine, rangés parmi eux, ne comptent pas).
    fn found_tools(payload: &serde_json::Value) -> Vec<String> {
        payload["results"]
            .as_array()
            .expect("resultats")
            .iter()
            .filter_map(|entry| {
                let (server, tool) = (entry["server"].as_str()?, entry["tool"].as_str()?);
                // A skill of this machine is read with mcphub/skill_read: not one of the test's tools.
                (!(server == "mcphub" && tool == "skill_read"))
                    .then(|| format!("{}/{}", server, tool))
            })
            .collect()
    }

    #[tokio::test]
    async fn feedback_only_reorders_ties_in_the_same_thread() {
        let hub = routed_hub().await;
        hub.search_engine.lock().await.build_index(vec![
            routed_tool("files", "alpha", "Retrieve zebranotes"),
            routed_tool("files", "bravo", "Retrieve zebranotes"),
        ]);
        let request = |thread| json!({"query":"zebranotes","_mcphub_context":{"cwd":"/fixture","session":"window","feedback_thread":thread}});
        let before = found_tools(&search_payload(&hub, request(1)).await);
        assert_eq!(before.len(), 2);
        let origin = CallOrigin::from_args(&request(1));
        let scope = crate::feedback::scope(
            origin.session.as_ref(),
            session_root(&origin).as_deref(),
            None,
            current_profile().as_deref(),
            Some(1),
        )
        .unwrap();
        {
            let mut m = hub.metrics.lock().await;
            let c = m
                .feedback
                .choose(scope, "files", before[0].strip_prefix("files/").unwrap())
                .unwrap();
            m.feedback.finish(c, false);
        }
        let after = found_tools(&search_payload(&hub, request(1)).await);
        assert_eq!(after[0], before[1]);
        assert_eq!(found_tools(&search_payload(&hub, request(2)).await), before);
    }
    #[tokio::test]
    async fn translated_success_breaks_ties_only_in_the_current_project() {
        let hub = routed_hub().await;
        hub.search_engine.lock().await.build_index(vec![
            routed_tool("files", "alpha", "Read file zebranotes"),
            routed_tool("files", "bravo", "Read file zebranotes"),
        ]);
        let request = |root: &str, query: &str, expand| json!({"query":query,"expand":expand,"server":"files","_mcphub_context":{"cwd":root,"session":"window","feedback_thread":3}});
        let initial = request("/fixture", "lire un fichier zebranotes", true);
        let before = found_tools(&search_payload(&hub, initial.clone()).await);
        assert_eq!(before.len(), 2);
        let origin = CallOrigin::from_args(&initial);
        let scope = crate::feedback::scope(
            origin.session.as_ref(),
            session_root(&origin).as_deref(),
            None,
            current_profile().as_deref(),
            Some(3),
        )
        .unwrap();
        {
            let mut metrics = hub.metrics.lock().await;
            let choice = metrics
                .feedback
                .choose(scope, "files", before[1].strip_prefix("files/").unwrap())
                .unwrap();
            metrics.feedback.finish(choice, true);
        }
        let translated = |root| request(root, "read file zebranotes", false);
        assert_eq!(
            found_tools(&search_payload(&hub, translated("/other")).await),
            before
        );
        assert_eq!(
            found_tools(&search_payload(&hub, translated("/fixture")).await)[0],
            before[1]
        );
    }

    #[tokio::test]
    async fn mcphub_search_rend_les_serveurs_avec_la_premiere_page() {
        let hub = routed_hub().await;
        let store = json!({
            "server": "store",
            "intent": STORE_INTENT,
            "all_tools": ["api_request", "list_apps"],
        });

        // Les mots de recherche de la config font sortir l'outil générique en tête, l'intent du
        // serveur (« screenshots, review ») fait passer son autre outil devant l'envoi d'un
        // fichier dans un bucket, et la réponse dit à quoi sert le serveur et le nom de tous ses
        // outils.
        let payload = search_payload(
            &hub,
            json!({ "query": "upload screenshots and submit for review" }),
        )
        .await;
        assert_eq!(
            found_tools(&payload),
            ["store/api_request", "store/list_apps", "files/put_object"]
        );
        assert_eq!(payload["servers"], json!([store]));
        let hint = payload["hint"].as_str().expect("conseil");
        assert!(hint.starts_with(SEARCH_HINT_COMPACT), "{}", hint);
        assert!(hint.ends_with(SEARCH_HINT_SERVERS), "{}", hint);

        // Aucun outil ne répond, mais un serveur visé : ses outils, et le conseil qui va avec.
        let payload = search_payload(&hub, json!({ "query": "zzzz", "server": "store" })).await;
        assert!(found_tools(&payload).is_empty());
        assert_eq!(payload["servers"], json!([store]));
        assert_eq!(payload["hint"], json!(SEARCH_HINT_SERVERS_ONLY));

        // La demande est le nom même de l'outil : l'agent sait ce qu'il cherche, rien de plus.
        let payload =
            search_payload(&hub, json!({ "query": "list_apps", "server": "store" })).await;
        assert_eq!(found_tools(&payload), ["store/list_apps"]);
        assert!(payload.get("servers").is_none());
        assert_eq!(payload["hint"], json!(SEARCH_HINT_COMPACT));

        // Pages suivantes : la première a déjà tout dit.
        let payload = search_payload(
            &hub,
            json!({ "query": "upload screenshots and submit for review", "offset": 1 }),
        )
        .await;
        assert!(payload.get("servers").is_none());

        // Mode détaillé : chaque outil a son schéma, le conseil sur `servers` reste.
        let payload = search_payload(
            &hub,
            json!({ "query": "upload screenshots and submit for review", "expand": true }),
        )
        .await;
        assert_eq!(payload["servers"], json!([store]));
        assert_eq!(payload["hint"], json!(SEARCH_HINT_SERVERS));

        // Sans demande, la liste des outils n'est la réponse d'aucun serveur à une tâche.
        let payload = search_payload(&hub, json!({ "query": "", "expand": true })).await;
        assert_eq!(found_tools(&payload).len(), 3);
        assert!(payload.get("servers").is_none());
        assert!(payload.get("hint").is_none());
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn le_total_compte_ce_que_l_appelant_peut_trouver() {
        let hub = routed_hub().await;
        let engine = hub.search_engine.lock().await;
        let servers =
            |names: &[&str]| -> Vec<String> { names.iter().map(|name| name.to_string()).collect() };
        let everything = servers(&["files", "store"]);

        assert_eq!(findable_tool_count(&engine, &everything, &|_| true), 3);
        // Un serveur fermé à l'appelant n'est pas compté.
        assert_eq!(
            findable_tool_count(&engine, &servers(&["files"]), &|_| true),
            1
        );
        // Ni un outil que son profil masque sur un serveur qui lui est ouvert.
        assert_eq!(
            findable_tool_count(&engine, &everything, &|tool| tool.original_name
                != "api_request"),
            2
        );
        assert_eq!(findable_tool_count(&engine, &[], &|_| true), 0);
        drop(engine);
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn mcphub_search_ne_dit_rien_d_un_serveur_ferme_au_compte_client() {
        let dir = std::env::temp_dir().join(format!("mcphub-search-tenant-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dossier temporaire");
        let projects = dir.join("projects.json");
        std::fs::write(
            &projects,
            json!({"projects": {"acme": {
                "workspaces": [dir.join("acme").display().to_string()],
                "tenant": "acme",
                "credentials": {},
                "sharedServers": ["files"]
            }}})
            .to_string(),
        )
        .expect("projects.json");
        let mut hub = routed_hub().await;
        hub.tenants = Arc::new(crate::tenant::Registry::new(projects));
        let from_acme = |query: &str| {
            json!({
                "query": query,
                "_mcphub_context": { "working_dir": dir.join("acme").display().to_string() }
            })
        };
        let files = json!({ "server": "files", "all_tools": ["put_object"] });

        // Le serveur partagé avec ce compte est décrit comme ailleurs.
        let payload = search_payload(&hub, from_acme("send a file to a bucket")).await;
        assert_eq!(found_tools(&payload), ["files/put_object"]);
        assert_eq!(payload["servers"], json!([files]));
        // Le total ne compte que ses outils : les deux de `store` n'y sont pas.
        assert_eq!(payload["total_indexed"], json!(1));
        let open = search_payload(&hub, json!({ "query": "send a file to a bucket" })).await;
        assert_eq!(open["total_indexed"], json!(3));
        // Viser un serveur ne change pas ce total : il dit ce que l'appelant peut trouver, pas
        // ce que cette recherche a parcouru (`total_servers`).
        for aimed in [
            json!({ "query": "send a file", "server": "store" }),
            json!({ "query": "api_request" }),
            json!({ "query": "store listing" }),
        ] {
            let payload = search_payload(&hub, aimed.clone()).await;
            assert_eq!(payload["server_filter"], json!("store"), "{}", aimed);
            assert_eq!(payload["total_servers"], json!(1), "{}", aimed);
            assert_eq!(payload["total_indexed"], json!(3), "{}", aimed);
        }

        // `store` ne lui est pas ouvert : ni le nom exact d'un de ses outils, ni les mots de
        // son `intent` ou de ses mots de recherche ne font sortir ce serveur, ce à quoi il sert
        // ou le nom de ses outils.
        for query in [
            "api_request",
            "list apps",
            "upload screenshots and submit for review",
            "App Store Connect listing",
        ] {
            let payload = search_payload(&hub, from_acme(query)).await;
            assert!(payload["server_filter"].is_null(), "{}: {}", query, payload);
            assert_eq!(payload["total_servers"], json!(1), "{}: {}", query, payload);
            assert_eq!(payload["total_indexed"], json!(1), "{}: {}", query, payload);
            for tool in found_tools(&payload) {
                assert!(tool.starts_with("files/"), "{}: {}", query, payload);
            }
            if let Some(servers) = payload.get("servers") {
                assert_eq!(servers, &json!([files]), "{}: {}", query, payload);
            }
            if let Some(available) = payload.get("available_servers") {
                assert_eq!(available, &json!(["files"]), "{}: {}", query, payload);
            }
            let reason = payload["routing"]["reason"].as_str().unwrap_or("");
            assert!(!reason.contains("store"), "{}: {}", query, payload);
        }
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cooldown_classifies_quota_and_rate_limit_errors() {
        assert_eq!(
            classify_cooldown_error(
                "HTTP 402 Payment Required: Insufficient credits to perform this request"
            ),
            Some(CooldownKind::QuotaExhausted)
        );
        assert_eq!(
            classify_cooldown_error("Error: monthly limit reached for this API key"),
            Some(CooldownKind::QuotaExhausted)
        );
        assert_eq!(
            classify_cooldown_error("HTTP 429 Too Many Requests: rate limit exceeded"),
            Some(CooldownKind::RateLimit)
        );
        assert_eq!(classify_cooldown_error("Unknown argument 'foo'"), None);
        assert_eq!(
            classify_cooldown_error("Fetched 429 rows from table users"),
            None
        );
    }

    #[tokio::test]
    async fn cooldown_suggests_connected_alternative_and_respects_clear() {
        let entry = |name: &str| {
            crate::config::parse_server_entry(
                name,
                &json!({ "command": "/bin/sh" }),
                None,
                &|value: &str| Ok(value.to_string()),
            )
            .expect("valid server")
        };
        let hub = ProxyServer::new(ProxyConfig {
            servers: HashMap::from([
                ("firecrawl".to_string(), entry("firecrawl")),
                ("deepcrawl".to_string(), entry("deepcrawl")),
            ]),
            audit: crate::audit::AuditConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        });
        {
            let mut engine = hub.search_engine.lock().await;
            engine.build_index(vec![
                IndexedTool {
                    name: "firecrawl__firecrawl_scrape".into(),
                    description: "Scrape a web page URL into clean markdown".into(),
                    server_name: "firecrawl".into(),
                    original_name: "firecrawl_scrape".into(),
                    untrusted_output: false,
                    tool_def: ToolDef {
                        name: "firecrawl_scrape".into(),
                        title: None,
                        description: "Scrape a web page URL into clean markdown".into(),
                        input_schema: json!({"type": "object", "properties": {"url": {"type": "string"}}}),
                        annotations: None,
                        output_schema: None,
                    },
                },
                IndexedTool {
                    name: "deepcrawl__deepcrawl_scrape".into(),
                    description: "Scrape a web page URL into clean markdown".into(),
                    server_name: "deepcrawl".into(),
                    original_name: "deepcrawl_scrape".into(),
                    untrusted_output: false,
                    tool_def: ToolDef {
                        name: "deepcrawl_scrape".into(),
                        title: None,
                        description: "Scrape a web page URL into clean markdown".into(),
                        input_schema: json!({"type": "object", "properties": {"url": {"type": "string"}}}),
                        annotations: None,
                        output_schema: None,
                    },
                },
            ]);
        }

        hub.record_cooldown(
            "firecrawl",
            CooldownKind::QuotaExhausted,
            "Insufficient credits",
        );
        let active = hub.active_cooldown("firecrawl").expect("cooldown active");
        assert_eq!(active.1, CooldownKind::QuotaExhausted);

        let alt = hub
            .find_alternative_server("firecrawl", "firecrawl_scrape", &Context::Hub)
            .await;
        assert_eq!(
            alt,
            Some(("deepcrawl".to_string(), "deepcrawl_scrape".to_string()))
        );

        // If the alternative is also cooled down, no alternative is suggested.
        hub.record_cooldown("deepcrawl", CooldownKind::RateLimit, "HTTP 429");
        assert!(hub
            .find_alternative_server("firecrawl", "firecrawl_scrape", &Context::Hub)
            .await
            .is_none());

        hub.clear_cooldown("firecrawl");
        assert!(hub.active_cooldown("firecrawl").is_none());
    }
}
