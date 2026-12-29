/// Child process manager: spawn MCP servers, communicate over stdio, manage lifecycle.
///
/// Verrous : la table globale des pools n'est jamais tenue pendant une attente (appel, ping).
/// Aucun verrou n'est tenu pendant l'attente d'une réponse : un serveur distant reçoit ses
/// requêtes HTTP en parallèle, un processus local multiplexe les siennes par identifiant
/// JSON-RPC (une tâche lectrice par processus, écritures sur stdin sérialisées par un verrou
/// tenu le temps d'une ligne).
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex};

pub use crate::config::ServerConfig;
use crate::protocol::ToolDef;
use crate::redaction::redact_text;

mod admission;
mod pressure;

/// Préfixe d'une erreur où la requête n'a jamais atteint le serveur : la relancer est sans risque.
pub const NOT_SENT: &str = "[non transmis]";

/// Clé `_meta` d'un `tools/call` qui porte le dossier de la session à l'origine de l'appel, au format
/// d'une réponse `roots/list` : un serveur partagé par plusieurs sessions sait ainsi, appel par appel
/// et sans aller-retour, dans quel projet il travaille.
pub const ROOTS_META: &str = "com.soflution.mcphub/roots";
const COURLY_META: &str = "com.soflution.mcphub/courly-login";

tokio::task_local! {
    /// Dossier de la session dont vient l'appel en cours (`working_dir`, sinon le dossier du client).
    pub static CALL_ROOT: Option<std::path::PathBuf>;
}

/// Clé `_meta` d'un `tools/call` qui porte la conversation à l'origine de l'appel : son identifiant
/// (propre au client McpHub de cette conversation) et le nom de l'application de l'agent. Un serveur
/// partagé par plusieurs conversations (un navigateur piloté) sait ainsi à qui est chaque onglet.
pub const SESSION_META: &str = "com.soflution.mcphub/session";

/// Notification que McpHub envoie à un serveur local quand une conversation qui l'a appelé est
/// terminée (son client McpHub s'est déconnecté) : `{"id": ..., "client": ...}`, les mêmes valeurs
/// que `SESSION_META`. Envoyée aux seuls serveurs qui l'ont demandée à l'`initialize`
/// (`capabilities.experimental["com.soflution.mcphub/session"]`).
pub const SESSION_CLOSED_NOTIFICATION: &str = "notifications/com.soflution.mcphub/session/closed";

/// Notification qu'un serveur local envoie à McpHub quand il commence à garder un état en mémoire
/// (premier onglet ouvert, simulateur démarré) et quand il n'en garde plus : `{"holdsState": bool}`.
/// Tant qu'il en garde un, il n'est pas arrêté pour inactivité.
pub const STATE_NOTIFICATION: &str = "notifications/com.soflution.mcphub/state";
/// Un serveur renvoie les garde-fous qu'il apporte, quand son utilisateur les a changés dans ses
/// propres réglages : `{"routes": [...]}`, comme dans sa réponse à `initialize`.
pub const GUARDRAILS_NOTIFICATION: &str = "notifications/com.soflution.mcphub/guardrails";

/// La conversation dont vient un appel, telle que son client McpHub la déclare.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallSession {
    pub id: String,
    /// Nom de l'application de l'agent (`clientInfo.name` : « claude-code », « cursor »).
    pub client: Option<String>,
}

impl CallSession {
    pub fn to_json(&self) -> serde_json::Value {
        let mut session = serde_json::Map::new();
        session.insert("id".into(), serde_json::json!(self.id));
        if let Some(client) = &self.client {
            session.insert("client".into(), serde_json::json!(client));
        }
        serde_json::Value::Object(session)
    }
}

tokio::task_local! {
    /// Conversation dont vient l'appel en cours, si son client l'a déclarée.
    pub static CALL_SESSION: Option<CallSession>;
}

/// La conversation à l'origine de l'appel en cours, si elle est connue.
pub fn call_session() -> Option<CallSession> {
    CALL_SESSION
        .try_with(|session| session.clone())
        .ok()
        .flatten()
}

/// Vrai pour un serveur joint par une adresse hors de cette machine. Un serveur lancé ici, ou joint
/// par une adresse de bouclage écrite en chiffres (`127.0.0.1`, `[::1]`), tourne sur cette machine :
/// le dossier et la conversation de l'appel n'en sortent pas. Un nom, `localhost` compris, peut être
/// résolu ailleurs : il compte comme distant.
fn leaves_this_machine(url: Option<&str>) -> bool {
    let Some(url) = url else {
        return false;
    };
    let address = reqwest::Url::parse(url).ok().and_then(|url| {
        url.host_str().and_then(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .ok()
        })
    });
    !address.is_some_and(|address| address.is_loopback())
}

/// Compteur des jetons de progression : un jeton par appel, jamais réutilisé tant que McpHub tourne.
static NEXT_PROGRESS_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Le `_meta` d'un `tools/call`.
///
/// Serveur de cette machine : le dossier et la conversation de l'appel en cours, s'ils sont connus.
///
/// Serveur distant : jamais ces deux-là (le chemin d'un dossier de cette machine et un identifiant
/// de conversation ne sortent pas vers le service d'un tiers), mais un `progressToken`. Sans lui, un
/// serveur répond en un seul bloc à la fin de l'appel : la connexion reste muette pendant tout le
/// travail et une passerelle placée devant lui la ferme (504 après 30 s chez certains hébergeurs).
/// Avec lui, un serveur qui sait le faire répond en flux et envoie des `notifications/progress`,
/// que `RemoteClient` lit et écarte jusqu'à la réponse. Le jeton est un simple compteur.
fn call_meta(remote: bool) -> Option<serde_json::Value> {
    if remote {
        let token = NEXT_PROGRESS_TOKEN.fetch_add(1, Ordering::Relaxed);
        return Some(serde_json::json!({ "progressToken": token }));
    }
    let mut meta = serde_json::Map::new();
    if let Some(root) = call_root() {
        meta.insert(ROOTS_META.into(), roots_value(Some(&root)));
    }
    if let Some(session) = call_session() {
        meta.insert(SESSION_META.into(), session.to_json());
    }
    (!meta.is_empty()).then_some(serde_json::Value::Object(meta))
}

/// Le dossier de la session à l'origine de l'appel en cours, s'il est connu.
pub fn call_root() -> Option<std::path::PathBuf> {
    CALL_ROOT.try_with(|root| root.clone()).ok().flatten()
}

/// URI `file://` d'un dossier absolu, chaque octet hors des caractères non réservés encodé en %XX.
fn file_uri(path: &std::path::Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{:02X}", byte));
        }
    }
    uri
}

/// Distance d'édition (insertions, suppressions, substitutions) entre deux noms courts.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut current = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current.push(
                (previous[j] + cost)
                    .min(previous[j + 1] + 1)
                    .min(current[j] + 1),
            );
        }
        previous = current;
    }
    previous[b.len()]
}

/// Instance d'un serveur propre à un dossier de projet : `serveur#<empreinte du dossier>`.
/// Un serveur qui demande `roots/list` en reçoit une par projet : le dossier qu'il connaît ne
/// change jamais, quel que soit le nombre de conversations en parallèle.
pub fn is_root_instance(name: &str) -> bool {
    name.contains('#')
}

/// Nom du serveur sans l'empreinte du dossier (`filesystem#3f2a` → `filesystem`).
pub fn base_server(name: &str) -> &str {
    name.split_once('#').map(|(base, _)| base).unwrap_or(name)
}

/// Clé des épingles et de la quarantaine d'un serveur : son nom de base, sans l'instance de
/// tenant ni l'empreinte du dossier (`supabase@acme#3f2a` → `supabase`). Une seule clé partout
/// (revue, quarantaine, blocage), pour que toutes les instances partagent les mêmes épingles.
pub fn pin_key(name: &str) -> &str {
    let base = base_server(name);
    crate::tenant::split_instance(base)
        .map(|(server, _)| server)
        .unwrap_or(base)
}

fn root_tag(root: &std::path::Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    format!("{:08x}", hasher.finish() as u32)
}

/// Serveurs (clé de processus sans empreinte) qui ont demandé `roots/list` depuis le démarrage.
fn roots_servers() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<String>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<String>>> =
        std::sync::OnceLock::new();
    S.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Serveur qui dépend du dossier du projet : il a demandé `roots/list`, ou c'est le serveur de
/// fichiers officiel (ses dossiers autorisés sont les racines reçues).
fn uses_roots(name: &str, config: &ServerConfig) -> bool {
    roots_servers().contains(name)
        || std::iter::once(&config.command)
            .chain(config.args.iter())
            .any(|a| a.contains("server-filesystem"))
}

/// Les racines d'une session, au format MCP de `roots/list` : le dossier, nommé par son dernier élément.
pub fn roots_value(root: Option<&std::path::Path>) -> serde_json::Value {
    let roots: Vec<serde_json::Value> = root
        .map(|path| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            serde_json::json!({ "uri": file_uri(path), "name": name })
        })
        .into_iter()
        .collect();
    serde_json::Value::Array(roots)
}
/// Préfixe d'une erreur où la requête a été transmise sans réponse : l'outil a pu s'exécuter.
pub const UNKNOWN_OUTCOME: &str = "[issue inconnue]";

pub fn is_unknown_outcome(e: &str) -> bool {
    e.starts_with(UNKNOWN_OUTCOME)
}

pub fn is_not_sent(e: &str) -> bool {
    e.starts_with(NOT_SENT)
}

/// Échec d'un échange JSON-RPC, classé selon ce que le serveur a pu recevoir.
#[derive(Debug)]
enum CallError {
    /// Écriture impossible : le processus est mort, rien n'a été reçu.
    Dead(String),
    /// Le processus était occupé jusqu'à l'échéance : rien n'a été envoyé.
    Busy(String),
    /// Connexion perdue après l'envoi : l'effet est inconnu.
    Lost(String),
    /// Pas de réponse avant l'échéance après l'envoi : l'effet est inconnu.
    NoReply(String),
    /// Réponse d'erreur du serveur (JSON-RPC ou transport distant).
    Server(String),
}

impl CallError {
    fn into_message(self) -> String {
        match self {
            CallError::Dead(e) | CallError::Busy(e) => format!("{} {}", NOT_SENT, e),
            CallError::Lost(e) | CallError::NoReply(e) => format!("{} {}", UNKNOWN_OUTCOME, e),
            CallError::Server(e) => e,
        }
    }
}

type Reply = Result<serde_json::Value, CallError>;

/// Où en est l'envoi d'une requête. L'appelant qui renonce (délai dépassé) et la tâche qui
/// écrit se départagent par un seul échange atomique : soit la requête est abandonnée avant
/// le premier octet et ne sera jamais écrite, soit elle est considérée comme transmise.
#[derive(Clone)]
struct SendState(Arc<AtomicU8>);

impl SendState {
    const QUEUED: u8 = 0;
    const WRITING: u8 = 1;
    const SENT: u8 = 2;
    const ABANDONED: u8 = 3;

    fn new() -> Self {
        Self(Arc::new(AtomicU8::new(Self::QUEUED)))
    }

    /// Côté écriture : faux si l'appelant a déjà renoncé, rien ne doit alors être écrit.
    fn begin_write(&self) -> bool {
        self.0
            .compare_exchange(
                Self::QUEUED,
                Self::WRITING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn mark_sent(&self) {
        self.0.store(Self::SENT, Ordering::SeqCst);
    }

    /// Côté appelant : vrai si la requête est prouvée non envoyée (et ne le sera jamais).
    /// Une écriture commencée compte comme transmise : l'issue est alors inconnue.
    fn abandon(&self) -> bool {
        match self.0.compare_exchange(
            Self::QUEUED,
            Self::ABANDONED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => true,
            Err(actual) => actual == Self::ABANDONED,
        }
    }
}

/// Renonce à l'envoi si le futur de l'appel est abandonné avant l'écriture.
struct AbandonOnDrop<'a>(&'a SendState);

impl Drop for AbandonOnDrop<'_> {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

#[derive(Default)]
struct Waiting {
    form: Option<(u64, crate::forms::Session)>,
    replies: HashMap<u64, oneshot::Sender<Reply>>,
    /// Raison de l'arrêt de la lecture (processus mort, stdout fermé) : plus rien n'arrivera.
    closed: Option<String>,
}

/// Partie d'un processus local partagée entre les appelants, la tâche lectrice et les
/// tâches d'écriture.
struct StdioShared {
    form_capable: bool,
    revoked: Arc<AtomicBool>,
    server_name: String,
    stdin: Mutex<tokio::process::ChildStdin>,
    waiting: std::sync::Mutex<Waiting>,
    next_id: AtomicU64,
    /// Dossier de la session du dernier appel transmis : ce que `roots/list` répond.
    root: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// Le serveur a déclaré garder un état en mémoire (`STATE_NOTIFICATION`).
    holds_state: AtomicBool,
    /// Applications que McpHub ouvre à la demande de ce serveur (`launch` de sa config).
    launcher: crate::launcher::Launcher,
    /// Noms que ce serveur peut créer (`vaultWrite`) et relire (`vaultRead`) dans le coffre.
    vault: crate::vault_bridge::VaultBridge,
}

impl StdioShared {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        // Aucune section critique ne peut paniquer en laissant la table incohérente.
        self.waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register(&self, id: u64, reply: oneshot::Sender<Reply>) -> Result<(), CallError> {
        let mut waiting = self.waiting();
        if let Some(reason) = &waiting.closed {
            return Err(CallError::Dead(reason.clone()));
        }
        waiting.form = if self.form_capable && waiting.replies.is_empty() {
            crate::forms::active().map(|session| (id, session))
        } else {
            None
        };
        waiting.replies.insert(id, reply);
        Ok(())
    }

    fn form_current(&self, id: u64) -> bool {
        let waiting = self.waiting();
        !self.revoked.load(Ordering::SeqCst)
            && waiting.replies.len() == 1
            && waiting.replies.contains_key(&id)
            && waiting.form.as_ref().is_some_and(|(owner, _)| *owner == id)
    }
    fn forget(&self, id: u64) {
        let mut waiting = self.waiting();
        if waiting.form.as_ref().is_some_and(|(owner, _)| *owner == id) {
            waiting.form = None;
        }
        waiting.replies.remove(&id);
    }

    /// Fin de la lecture : tous les appels en attente sont libérés. Ceux déjà écrits y
    /// lisent une issue inconnue ; ceux pas encore écrits échoueront à l'écriture (non
    /// transmis) sans regarder cette réponse.
    fn close(&self, reason: String) {
        let pending = {
            let mut waiting = self.waiting();
            waiting.closed = Some(reason.clone());
            std::mem::take(&mut waiting.replies)
        };
        for (_, reply) in pending {
            let _ = reply.send(Err(CallError::Lost(reason.clone())));
        }
    }

    /// Route une ligne de stdout : réponse vers l'appel qui l'attend, requête du serveur,
    /// notification. Une réponse sans appel en attente (délai déjà dépassé) est ignorée.
    fn dispatch(self: &Arc<Self>, line: &str) {
        if line.is_empty() {
            return;
        }
        let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };

        if let Some(server_method) = parsed.get("method").and_then(|v| v.as_str()) {
            match parsed.get("id") {
                // Réponse écrite hors de la tâche lectrice : stdin plein ne doit jamais
                // empêcher de lire stdout.
                Some(request_id) => {
                    let inactive = self.revoked.load(Ordering::SeqCst);
                    if server_method == "elicitation/create" {
                        let owner = self.waiting().form.clone();
                        let shared = self.clone();
                        let request_id = request_id.clone();
                        let params = parsed.get("params").cloned().unwrap_or_default();
                        tokio::spawn(async move {
                            let mut answer = crate::forms::decline();
                            if let Some((id, session)) = &owner {
                                if !inactive
                                    && shared.form_current(*id)
                                    && session.current(pin_key(&shared.server_name))
                                {
                                    answer = session.ask(&params).await;
                                }
                            }
                            let mut stdin = shared.stdin.lock().await;
                            if !owner.as_ref().is_some_and(|(id, session)| {
                                shared.form_current(*id)
                                    && session.current(pin_key(&shared.server_name))
                            }) {
                                answer = crate::forms::decline();
                            }
                            let reply = serde_json::json!({"jsonrpc":"2.0","id":request_id,"result":answer});
                            let _ = stdin.write_all(format!("{reply}\n").as_bytes()).await;
                            let _ = stdin.flush().await;
                        });
                        return;
                    }
                    tokio::spawn(answer_server_request(
                        self.clone(),
                        inactive,
                        request_id.clone(),
                        server_method.to_string(),
                        parsed.get("params").cloned().unwrap_or_default(),
                    ));
                }
                None if server_method == "notifications/tools/list_changed" => {
                    if !self.revoked.load(Ordering::SeqCst) {
                        notify_tools_changed(&self.server_name, true);
                    }
                }
                None if server_method == STATE_NOTIFICATION => {
                    let holds = parsed
                        .get("params")
                        .and_then(|p| p.get("holdsState"))
                        .and_then(|v| v.as_bool());
                    if let Some(holds) = holds {
                        if self.holds_state.swap(holds, Ordering::SeqCst) != holds {
                            eprintln!(
                                "[McpHub][INFO] {} {}",
                                self.server_name,
                                if holds {
                                    "holds state: not idle-stopped until it releases it"
                                } else {
                                    "released its state"
                                }
                            );
                        }
                    }
                }
                None if server_method == GUARDRAILS_NOTIFICATION => {
                    // The server's user changed its guardrails in the server's own settings.
                    if self.revoked.load(Ordering::SeqCst) {
                        return;
                    }
                    let revoked = self.revoked.clone();
                    let server = self.server_name.clone();
                    let params = parsed.get("params").cloned().unwrap_or_default();
                    tokio::task::spawn_blocking(move || {
                        crate::guardrails::sync_from_notification(&server, &params, &revoked)
                    });
                }
                None if server_method == "notifications/message" => {
                    if self.form_capable {
                        return;
                    }
                    if let Some(params) = parsed.get("params") {
                        if let (Some(level), Some(data)) = (
                            params.get("level").and_then(|v| v.as_str()),
                            params.get("data").and_then(|v| v.as_str()),
                        ) {
                            eprintln!(
                                "[McpHub][{}][{}] {}",
                                self.server_name,
                                level.to_uppercase(),
                                redact_text(data)
                            );
                        }
                    }
                }
                None => {}
            }
            return;
        }

        let Some(id) = parsed.get("id").and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(reply) = self.waiting().replies.remove(&id) else {
            return;
        };
        let outcome = match parsed.get("error") {
            Some(error) => Err(CallError::Server(format!("MCP error: {}", error))),
            None => Ok(parsed
                .get_mut("result")
                .map(serde_json::Value::take)
                .unwrap_or_default()),
        };
        // L'appelant a pu renoncer entre-temps : sa réponse tardive est simplement perdue.
        let _ = reply.send(outcome);
    }
}

/// Retire l'appel de la table quand il se termine ou que son futur est abandonné.
struct Registered<'a> {
    shared: &'a StdioShared,
    id: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.shared.forget(self.id);
    }
}

/// Plus longue ligne acceptée d'un serveur enfant : au-delà, il est arrêté (une ligne sans fin
/// ferait tomber le démon faute de mémoire).
#[cfg(not(test))]
const MAX_CHILD_LINE: usize = 256 * 1024 * 1024;
#[cfg(test)]
const MAX_CHILD_LINE: usize = 1024 * 1024;

/// Tâche lectrice : une par processus, jusqu'à la fermeture de stdout.
async fn read_replies(
    shared: Arc<StdioShared>,
    mut stdout: BufReader<tokio::process::ChildStdout>,
    pid: Option<u32>,
) {
    let reason = loop {
        match crate::codemode::read_line_limited(&mut stdout, MAX_CHILD_LINE).await {
            Ok(Some(line)) => shared.dispatch(line.trim()),
            Ok(None) => break "Server closed connection".to_string(),
            Err(e) if e == crate::codemode::LINE_TOO_LONG => {
                if let Some(pid) = pid {
                    kill_group(pid);
                }
                let reason = format!(
                    "{} : message de plus de {} Mo sur stdout, serveur arrete",
                    shared.server_name,
                    MAX_CHILD_LINE / (1024 * 1024)
                );
                eprintln!("[McpHub][ERROR] {}", reason);
                break reason;
            }
            Err(e) => break format!("Read error: {}", e),
        }
    };
    shared.close(reason);
}

/// Once a write starts, its owner must keep polling until the frame is complete.
async fn write_request(
    shared: Arc<StdioShared>,
    line: Vec<u8>,
    state: SendState,
) -> Result<(), CallError> {
    let mut stdin = shared.stdin.lock().await;
    if !state.begin_write() {
        return Err(CallError::Busy("request abandoned before sending".into()));
    }
    // Le saut de ligne final est écrit en dernier : un échec d'écriture signifie qu'aucune
    // requête complète n'a été reçue.
    stdin
        .write_all(&line)
        .await
        .map_err(|e| CallError::Dead(format!("Write error: {}", e)))?;
    state.mark_sent();
    stdin
        .flush()
        .await
        .map_err(|e| CallError::Lost(format!("Flush error: {}", e)))
}

// Do not let an echoed code reach the model or the audit trail.
fn protect_login_reply(reply: Reply, code: &str) -> Reply {
    match reply {
        Ok(value) if value.to_string().contains(code) => Err(CallError::Server(
            "Private sign-in response withheld.".into(),
        )),
        Err(CallError::Server(_)) => Err(CallError::Server("Private sign-in failed.".into())),
        other => other,
    }
}

struct StdioProcess {
    shared: Arc<StdioShared>,
    child: Mutex<Child>,
}

impl StdioProcess {
    fn start(
        server_name: &str,
        child: Child,
        stdin: tokio::process::ChildStdin,
        stdout: tokio::process::ChildStdout,
        config: &ServerConfig,
        revoked: Arc<AtomicBool>,
    ) -> Self {
        let shared = Arc::new(StdioShared {
            form_capable: crate::forms::enabled(server_name),
            revoked,
            server_name: server_name.to_string(),
            stdin: Mutex::new(stdin),
            waiting: std::sync::Mutex::new(Waiting::default()),
            next_id: AtomicU64::new(1),
            root: std::sync::Mutex::new(None),
            holds_state: AtomicBool::new(false),
            launcher: crate::launcher::Launcher::new(config.launch.clone()),
            vault: crate::vault_bridge::VaultBridge::new(
                config.vault_write.clone(),
                config.vault_read.clone(),
            ),
        });
        let pid = child.id();
        tokio::spawn(read_replies(shared.clone(), BufReader::new(stdout), pid));
        Self {
            shared,
            child: Mutex::new(child),
        }
    }

    async fn kill(&self) {
        let mut child = self.child.lock().await;
        if let Some(pid) = child.id() {
            kill_group(pid);
        }
        let _ = child.kill().await;
    }

    async fn exited(&self) -> Result<Option<String>, String> {
        match self.child.lock().await.try_wait() {
            Ok(Some(status)) => Ok(Some(status.to_string())),
            Ok(None) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Un échange : l'appel s'inscrit dans la table avant d'écrire (la réponse ne peut pas
    /// arriver avant), puis attend sa réponse sans tenir aucun verrou.
    async fn request(&self, method: &str, params: serde_json::Value, state: &SendState) -> Reply {
        let shared = &self.shared;
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        #[derive(serde::Serialize)]
        struct Request<'a> {
            id: u64,
            jsonrpc: &'static str,
            method: &'a str,
            params: &'a serde_json::Value,
        }
        let request = Request {
            id,
            jsonrpc: "2.0",
            method,
            params: &params,
        };
        let mut line =
            serde_json::to_vec(&request).map_err(|e| CallError::Server(e.to_string()))?;
        line.push(b'\n');

        let (reply, answered) = oneshot::channel();
        shared.register(id, reply)?;
        let _registered = Registered { shared, id };
        let _abandon = AbandonOnDrop(state);

        // Poll once inline. If the pipe stalls, transfer the same future to a
        // detached task before yielding so cancellation cannot split a frame.
        let mut write = Box::pin(write_request(shared.clone(), line, state.clone()));
        if let Some(written) = futures_util::FutureExt::now_or_never(write.as_mut()) {
            written?;
        } else {
            match tokio::spawn(write).await {
                Ok(written) => written?,
                Err(e) if state.abandon() => {
                    return Err(CallError::Dead(format!("Write task stopped: {}", e)))
                }
                Err(e) => return Err(CallError::Lost(format!("Write task stopped: {}", e))),
            }
        }

        answered
            .await
            .unwrap_or_else(|_| Err(CallError::Lost("Server closed connection".into())))
    }

    /// Note le dossier de la session de l'appel qui part ; s'il change, le serveur en est averti
    /// (`notifications/roots/list_changed`) avant de recevoir l'appel.
    async fn note_root(&self, root: &std::path::Path) {
        let changed = {
            let mut current = self
                .shared
                .root
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = current.as_deref() != Some(root);
            *current = Some(root.to_path_buf());
            changed
        };
        if changed {
            // Au mieux : un serveur qui ne lit plus recevra quand même l'appel et son `_meta`.
            let _ = self
                .notify("notifications/roots/list_changed", serde_json::json!({}))
                .await;
        }
    }

    async fn notify(&self, method: &str, params: serde_json::Value) -> Result<(), String> {
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_vec(&notification).map_err(|e| e.to_string())?;
        line.push(b'\n');
        tokio::spawn(write_request(self.shared.clone(), line, SendState::new()))
            .await
            .map_err(|e| format!("Write task stopped: {}", e))?
            .map_err(|e| match e {
                CallError::Dead(e)
                | CallError::Busy(e)
                | CallError::Lost(e)
                | CallError::NoReply(e)
                | CallError::Server(e) => e,
            })
    }
}

enum Link {
    Stdio(Box<StdioProcess>),
    Http(Arc<crate::remote::RemoteClient>),
}

/// Une instance du pool et le nombre d'appels qu'elle traite en ce moment.
struct Instance {
    link: Link,
    in_flight: AtomicUsize,
    /// Le serveur a demandé à l'`initialize` d'être prévenu des conversations terminées.
    session_events: AtomicBool,
    /// Le serveur a déclaré l'extension des skills, et sa configuration permet de les relayer.
    offers_skills: AtomicBool,
}

/// Compte un appel en cours, y compris si son futur est abandonné (délai dépassé).
struct InFlight<'a>(&'a AtomicUsize);

impl<'a> InFlight<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Instance {
    fn new(link: Link) -> Self {
        Self {
            link,
            in_flight: AtomicUsize::new(0),
            session_events: AtomicBool::new(false),
            offers_skills: AtomicBool::new(false),
        }
    }

    fn busy(&self) -> bool {
        self.in_flight.load(Ordering::SeqCst) > 0
    }

    async fn kill(&self) {
        match &self.link {
            Link::Stdio(proc) => proc.kill().await,
            Link::Http(remote) => remote.close().await,
        }
    }

    /// Un échange JSON-RPC, sans verrou tenu pendant l'attente de la réponse.
    /// Note le dossier de la session de l'appel qui part (serveurs locaux : seuls à demander `roots/list`).
    async fn note_root(&self, root: &std::path::Path) {
        if let Link::Stdio(proc) = &self.link {
            proc.note_root(root).await;
        }
    }

    async fn request(&self, method: &str, params: serde_json::Value, state: &SendState) -> Reply {
        match &self.link {
            Link::Http(remote) => {
                state.mark_sent();
                remote
                    .request(method, params)
                    .await
                    .map_err(CallError::Server)
            }
            Link::Stdio(proc) => proc.request(method, params, state).await,
        }
    }

    async fn interactive_request(
        &self,
        method: &str,
        params: serde_json::Value,
        state: &SendState,
        revoked: &AtomicBool,
    ) -> Reply {
        let session = crate::forms::active().filter(|_| method == "tools/call");
        let Some(session) = session else {
            let reply = self.request(method, params, state).await?;
            return if reply["resultType"] == "input_required" {
                Err(CallError::Server("No eligible responder".into()))
            } else {
                Ok(reply)
            };
        };
        let mut reply = self.request(method, params.clone(), state).await?;
        for _ in 0..4 {
            if reply["resultType"] != "input_required" {
                return Ok(reply);
            }
            let refuse = || CallError::Server("Form continuation refused".into());
            if matches!(&self.link,Link::Stdio(proc) if !proc.shared.form_capable)
                || !session.continuation()
                || revoked.load(Ordering::SeqCst)
            {
                return Err(refuse());
            }
            let questions = reply["inputRequests"]
                .as_object()
                .filter(|q| q.len() == 1)
                .ok_or_else(refuse)?;
            let (key, question) = questions.iter().next().ok_or_else(refuse)?;
            if question["method"] != "elicitation/create" || key.len() > 128 {
                return Err(refuse());
            }
            let answer = session.ask(&question["params"]).await;
            if revoked.load(Ordering::SeqCst) || answer["action"] != "accept" {
                return Err(refuse());
            }
            let mut next = params.clone();
            next["inputResponses"] = serde_json::json!({(key):answer});
            if let Some(token) = reply.get("requestState") {
                session.protect(token);
                next["requestState"] = token.clone();
            }
            // The first leg was sent. Never restart a failed continuation as a fresh call.
            reply = self
                .request(method, next, &SendState::new())
                .await
                .map_err(|_| CallError::Lost("Form continuation interrupted".into()))?;
        }
        if reply["resultType"] == "input_required" {
            return Err(CallError::Server("Too many form steps".into()));
        }
        Ok(reply)
    }
    async fn notify(&self, method: &str, params: serde_json::Value) -> Result<(), String> {
        match &self.link {
            Link::Http(remote) => remote.notify(method, params).await,
            Link::Stdio(proc) => proc.notify(method, params).await,
        }
    }
}

/// De quoi arrêter un processus sans attendre quoi que ce soit de lui.
enum KillHandle {
    Pid(u32),
    Remote(Arc<crate::remote::RemoteClient>),
}

/// Tue le groupe de processus entier : `npx` et le `node` qu'il a lancé, par exemple.
pub fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: killpg n'accède à aucune mémoire ; un groupe déjà disparu renvoie ESRCH.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Immutable snapshot: the index and definitions are always replaced together.
struct LiveTools {
    definitions: Vec<ToolDef>,
    by_name: HashMap<String, usize>,
}

impl LiveTools {
    fn new(definitions: Vec<ToolDef>) -> Self {
        let mut by_name = HashMap::with_capacity(definitions.len());
        for (index, tool) in definitions.iter().enumerate() {
            // Preserve the first match of the original linear lookup, even across pages.
            by_name.entry(tool.name.clone()).or_insert(index);
        }
        Self {
            definitions,
            by_name,
        }
    }

    fn get(&self, name: &str) -> Option<&ToolDef> {
        self.by_name
            .get(name)
            .map(|&index| &self.definitions[index])
    }
}

#[derive(Debug)]
pub struct VaultUnavailable;

fn trusted_vault_shape(config: &ServerConfig) -> bool {
    config.url.is_none()
        && config.args.is_empty()
        && config.env.is_empty()
        && config.inherit_env.is_empty()
        && config.tenant.is_none()
        && config.pool <= 1
        && std::path::Path::new(&config.command).is_absolute()
}

fn vault_digest(command: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(command).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).ok()?;
    Some(format!("{:x}", digest.finalize()))
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

struct ServerPool {
    revoked: Arc<AtomicBool>,
    generation: u64,
    vault_hash: Option<String>,
    procs: Vec<Arc<Instance>>,
    handles: Vec<KillHandle>,
    /// Outils annoncés, relus quand le serveur signale un changement (`tools/list_changed`).
    tools: std::sync::Mutex<Arc<LiveTools>>,
    request_timeout_secs: u64,
    next_idx: AtomicUsize,
    last_used_ms: AtomicU64,
    hot_until_ms: AtomicU64,
    /// `idleTimeout` du serveur, None = le délai des réglages.
    idle_timeout: Option<crate::config::IdleTimeout>,
    /// Conversations qui ont appelé ce serveur et dont il attend d'apprendre la fin.
    sessions: std::sync::Mutex<HashSet<String>>,
}

impl ServerPool {
    fn tools(&self) -> Arc<LiveTools> {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn touch(&self) {
        self.last_used_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        Duration::from_millis(now_ms().saturating_sub(self.last_used_ms.load(Ordering::Relaxed)))
    }

    /// L'instance la moins chargée (`pool` > 1), à tour de rôle en cas d'égalité. Chaque
    /// instance accepte plusieurs appels en vol : `pool` répartit la charge, il ne la borne pas.
    fn pick(&self) -> Arc<Instance> {
        let count = self.procs.len();
        let first = self.next_idx.fetch_add(1, Ordering::Relaxed) % count;
        let mut best = &self.procs[first];
        for offset in 1..count {
            let candidate = &self.procs[(first + offset) % count];
            if candidate.in_flight.load(Ordering::SeqCst) < best.in_flight.load(Ordering::SeqCst) {
                best = candidate;
            }
        }
        best.clone()
    }

    fn busy(&self) -> bool {
        self.procs.iter().any(|p| p.busy())
    }

    /// Note la conversation d'un appel, si le serveur veut apprendre sa fin.
    fn note_session(&self, session: &CallSession) {
        if self
            .procs
            .iter()
            .any(|p| p.session_events.load(Ordering::SeqCst))
        {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Borné : une conversation dont la fin n'arrive jamais (agent branché sans le client
            // McpHub) ne fait pas grossir la liste sans fin.
            if sessions.len() < 4096 {
                sessions.insert(session.id.clone());
            }
        }
    }

    /// Oublie une conversation ; `true` si ce serveur l'avait vue.
    fn forget_session(&self, id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
    }

    fn has_sessions(&self) -> bool {
        !self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    fn process_groups(&self) -> impl Iterator<Item = u32> + '_ {
        self.handles.iter().filter_map(|handle| match handle {
            KillHandle::Pid(pid) => Some(*pid),
            KillHandle::Remote(_) => None,
        })
    }

    /// Une instance au moins a déclaré garder un état en mémoire.
    fn holds_state(&self) -> bool {
        self.procs.iter().any(|p| match &p.link {
            Link::Stdio(proc) => proc.shared.holds_state.load(Ordering::SeqCst),
            Link::Http(_) => false,
        })
    }

    /// Attend la fin des appels en cours, `max` au plus ; `true` s'il n'en reste aucun.
    async fn drain(&self, max: Duration) -> bool {
        let start = Instant::now();
        while self.busy() {
            if start.elapsed() >= max {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        true
    }

    async fn kill_now(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        for handle in &self.handles {
            match handle {
                KillHandle::Pid(pid) => kill_group(*pid),
                KillHandle::Remote(remote) => remote.close().await,
            }
        }
    }
}

/// Laisse finir les appels en cours d'un serveur qu'on va arrêter, `STOP_DRAIN_MAX` au plus.
async fn wait_calls(name: &str, pool: &ServerPool) {
    if !pool.busy() {
        return;
    }
    eprintln!("[McpHub][INFO] {name}: waiting for its calls in progress before stopping it");
    if !pool.drain(STOP_DRAIN_MAX).await {
        eprintln!(
            "[McpHub][WARN] {name}: calls still running after {}s, stopped anyway",
            STOP_DRAIN_MAX.as_secs()
        );
    }
}

// Coalesce before enqueueing. A real notification always wins over a startup snapshot.
#[derive(Default)]
pub struct ToolChanges {
    dirty: std::sync::Mutex<std::collections::BTreeMap<String, bool>>,
    wake: tokio::sync::Notify,
}
impl ToolChanges {
    pub fn mark(&self, name: &str, relist: bool) {
        let mut dirty = self
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(old) = dirty.get_mut(name) {
            *old |= relist;
            return;
        }
        dirty.insert(name.to_owned(), relist);
        self.wake.notify_one();
    }
    pub fn take(&self) -> Option<(String, bool)> {
        self.dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_first()
    }
    pub async fn next(&self) -> (String, bool) {
        loop {
            if let Some(item) = self.take() {
                return item;
            }
            self.wake.notified().await;
        }
    }
    #[cfg(test)]
    async fn recv(&self) -> Option<String> {
        Some(self.next().await.0)
    }
}
fn tools_changed_channel() -> &'static std::sync::Mutex<std::sync::Weak<ToolChanges>> {
    static CHANNEL: std::sync::Mutex<std::sync::Weak<ToolChanges>> =
        std::sync::Mutex::new(std::sync::Weak::new());
    &CHANNEL
}
pub fn subscribe_tools_changed() -> Arc<ToolChanges> {
    let changes = Arc::new(ToolChanges::default());
    *tools_changed_channel()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(&changes);
    changes
}
pub(crate) fn notify_tools_changed(server: &str, relist: bool) {
    if let Some(changes) = tools_changed_channel()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upgrade()
    {
        changes.mark(server, relist)
    }
}
#[test]
fn bursts_are_bounded_and_never_lose_invalidations() {
    let queue = ToolChanges::default();
    for index in 0..10000 {
        queue.mark("a", index == 1)
    }
    queue.mark("b", false);
    assert_eq!(queue.take(), Some(("a".into(), true)));
    assert_eq!(queue.take(), Some(("b".into(), false)));
    assert!(queue.take().is_none());
}
/// Variables système transmises à tous les serveurs.
const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "__CF_USER_TEXT_ENCODING",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "TZ",
    "NVM_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
];

pub fn base_child_env(unsandboxed: bool, inherit: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for k in BASE_ENV {
        if let Ok(v) = std::env::var(k) {
            out.push((k.to_string(), v));
        }
    }
    // L'agent SSH permet de signer avec les clés : réservé aux serveurs non isolés.
    if unsandboxed {
        if let Ok(v) = std::env::var("SSH_AUTH_SOCK") {
            out.push(("SSH_AUTH_SOCK".into(), v));
        }
    }
    for k in inherit {
        if let Ok(v) = std::env::var(k) {
            out.push((k.clone(), v));
        }
    }
    out
}

/// Commande d'un serveur local, prête à lancer : sandbox, environnement minimal (jamais les
/// secrets chargés dans le démon), ses propres variables, groupe de processus dédié.
/// Utilisée par le démarrage normal et par le diagnostic du tableau de bord.
pub fn local_command(name: &str, config: &ServerConfig) -> Result<Command, String> {
    let (program, program_args) = crate::sandbox::wrap(
        name,
        config.sandbox.as_ref(),
        &config.command,
        &config.args,
        &config.env,
    )?;
    let mut cmd = Command::new(&program);
    cmd.args(&program_args).kill_on_drop(true);
    cmd.env_clear();
    // Instance d'un tenant : jamais l'agent SSH ni les variables héritées du démon.
    let inherit: &[String] = if config.tenant.is_some() {
        &[]
    } else {
        &config.inherit_env
    };
    for (k, v) in base_child_env(config.sandbox.is_none() && config.tenant.is_none(), inherit) {
        cmd.env(k, v);
    }
    for (k, v) in &config.env {
        cmd.env(k, v);
    }
    // Le premier dossier du client : le démon tourne ailleurs, où cette instance ne lit rien.
    let own = config.sandbox.as_ref().and_then(|spec| spec.only.as_ref());
    if let Some(dir) = own.and_then(|only| only.first()) {
        cmd.current_dir(dir);
    }
    // Le serveur peut ainsi expliquer lui-même un refus : il sait qu'il est isolé, et à quel niveau.
    if let Some(spec) = config
        .sandbox
        .as_ref()
        .filter(|_| program != config.command)
    {
        cmd.env("MCPHUB_SANDBOX", spec.mode.label());
    }
    #[cfg(unix)]
    cmd.process_group(0);
    Ok(cmd)
}

/// Sortie d'erreur d'un serveur enfant : ~/Library/Logs/McpHub/<serveur>.stderr.log (remise à zéro
/// au-delà de 1 Mo). Auparavant jetée, ce qui rendait les pannes de démarrage illisibles.
fn child_stderr(name: &str) -> Stdio {
    if crate::forms::enabled(name) {
        return Stdio::null();
    }
    if cfg!(test) {
        return Stdio::null();
    }
    let Some(home) = dirs::home_dir() else {
        return Stdio::null();
    };
    // Hors de ~/.McpHub : ce dossier est interdit aux serveurs isolés, et un serveur dont la
    // sortie d'erreur pointe vers un fichier interdit plante au démarrage (Node).
    let dir = home.join("Library").join("Logs").join("McpHub");
    if std::fs::create_dir_all(&dir).is_err() {
        return Stdio::null();
    }
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = dir.join(format!("{}.stderr.log", safe));
    rotate_stderr_logs(&dir, STDERR_LOG_CAP);
    watch_stderr_logs(dir);
    // Toujours en ajout : le fichier peut être vidé pendant que le serveur tourne (rotation)
    // sans que ses écritures suivantes ne laissent un trou.
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(&path) {
        Ok(f) => Stdio::from(f),
        Err(_) => Stdio::null(),
    }
}

/// Taille au-delà de laquelle le journal stderr d'un serveur est tourné.
const STDERR_LOG_CAP: u64 = 10 * 1024 * 1024;

/// Journaux stderr trop gros : copiés en `.1` (l'ancienne copie est remplacée), puis vidés.
/// Les serveurs écrivent en ajout : ils continuent au début du fichier vidé.
fn rotate_stderr_logs(dir: &std::path::Path, cap: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".stderr.log"));
        if !is_log || entry.metadata().map(|m| m.len() <= cap).unwrap_or(true) {
            continue;
        }
        let mut previous = path.clone().into_os_string();
        previous.push(".1");
        if let Err(e) = std::fs::copy(&path, &previous) {
            eprintln!(
                "[McpHub][WARN] rotation de {} impossible : {}",
                path.display(),
                e
            );
        }
        if let Err(e) = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(0))
        {
            eprintln!("[McpHub][WARN] journal {} non vide : {}", path.display(), e);
        }
    }
}

/// Une seule tâche pour tous les serveurs : les journaux sont plafonnés pendant l'exécution
/// aussi, pas seulement au démarrage.
fn watch_stderr_logs(dir: std::path::PathBuf) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    STARTED.call_once(|| {
        runtime.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tick.tick().await;
                let dir = dir.clone();
                let _ =
                    tokio::task::spawn_blocking(move || rotate_stderr_logs(&dir, STDERR_LOG_CAP))
                        .await;
            }
        });
    });
}

/// Après un démarrage raté, les appels qui attendaient reçoivent la même erreur pendant ce délai
/// au lieu de relancer chacun trois tentatives.
const START_FAILURE_MEMORY: Duration = Duration::from_secs(5);

/// Verrou de démarrage d'un serveur : dernier échec (instant, message) s'il y en a un.
type StartLock = Arc<Mutex<Option<(Instant, String)>>>;

pub struct ChildManager {
    admission: Option<admission::Queues>,
    configs: Arc<Mutex<HashMap<String, ServerConfig>>>,
    pools: Arc<Mutex<HashMap<String, Arc<ServerPool>>>>,
    /// Un verrou de démarrage par serveur : vingt premières requêtes = un seul démarrage.
    starting: Mutex<HashMap<String, StartLock>>,
    idle_timeout_ms: u64,
    request_timeout_secs: u64,
    /// Augmente à chaque serveur perdu, relancé ou arrêté : les réponses mises en cache avant
    /// ne sont plus servies (l'état du serveur a pu changer).
    epoch: AtomicU64,
    /// Serveurs préchauffés, épargnés par l'arrêt d'inactivité (voir `set_keep_warm`).
    keep_warm: std::sync::RwLock<HashSet<String>>,
    deferred: std::sync::Mutex<HashMap<String, u64>>,
    exclusive: std::sync::RwLock<HashSet<String>>,
}

mod reload;

/// Attente maximale des appels en cours d'un serveur qu'on arrête (relance, config changée, arrêt
/// du démon) : un clic à moitié fait ne meurt pas avec son processus. Sous les 20 s que launchd
/// laisse au démon avant de le tuer.
const STOP_DRAIN_MAX: Duration = Duration::from_secs(15);

/// Erreur de démarrage qui ne disparaît pas en réessayant : authentification refusée ou à
/// refaire, programme introuvable ou non exécutable. Tout le reste (connexion coupée, délai
/// dépassé, serveur occupé) peut passer au second essai et reste réessayé.
pub fn requires_intervention(error: &str) -> bool {
    let e = error.to_lowercase();
    // « jeton refuse (503 ...) » ou (429) est un incident du serveur d'autorisation, passager :
    // seuls les refus du jeton lui-même (400, 401, invalid_grant) sont définitifs.
    const AUTH: [&str; 11] = [
        "refuse l'authentification",
        "site_grant_or_subscription_required",
        "authentification refusee (401)",
        "(deja refuse :",
        "jeton refuse (400",
        "jeton refuse (401",
        "invalid_grant",
        "invalid_client",
        "connexion requise",
        "not authenticated",
        "api key is missing",
    ];
    AUTH.iter().any(|needle| e.contains(needle))
}

pub fn is_permanent_start_error(error: &str) -> bool {
    let e = error.to_lowercase();
    requires_intervention(error)
        // Avec la parenthèse : « os error 2 » est aussi le début de 23, 24 (trop de fichiers
        // ouverts) et 28 (disque plein), qui passent d'eux-mêmes.
        || (e.contains("failed to spawn")
            && (e.contains("(os error 2)") || e.contains("(os error 13)")))
}

impl ChildManager {
    pub fn new(
        configs: HashMap<String, ServerConfig>,
        idle_timeout_ms: u64,
        request_timeout_secs: u64,
    ) -> Self {
        Self {
            admission: admission::Queues::configured(),
            configs: Arc::new(Mutex::new(configs)),
            pools: Arc::new(Mutex::new(HashMap::new())),
            starting: Mutex::new(HashMap::new()),
            idle_timeout_ms,
            request_timeout_secs: request_timeout_secs.max(1),
            epoch: AtomicU64::new(0),
            keep_warm: std::sync::RwLock::new(HashSet::new()),
            deferred: std::sync::Mutex::new(HashMap::new()),
            exclusive: Default::default(),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Installe ou remplace la config d'une instance de tenant. Une instance dont la config
    /// change (secret modifié, config de base modifiée) est arrêtée et relancée au prochain appel.
    pub async fn set_instance_config(&self, name: &str, config: ServerConfig) {
        let changed = {
            let mut configs = self.configs.lock().await;
            let changed = configs.get(name).is_some_and(|old| *old != config);
            configs.insert(name.to_string(), config);
            changed
        };
        if changed {
            self.stop_server(name).await;
        }
    }

    /// Retire toutes les instances d'un tenant (configs et processus).
    pub async fn remove_tenant_instances(&self, tenant: &str) {
        let of_tenant =
            |name: &String| crate::tenant::split_instance(name).is_some_and(|(_, t)| t == tenant);
        let mut names: Vec<String> = self
            .configs
            .lock()
            .await
            .keys()
            .filter(|n| of_tenant(n))
            .cloned()
            .collect();
        names.extend(
            self.pools
                .lock()
                .await
                .keys()
                .filter(|n| of_tenant(n))
                .cloned(),
        );
        names.sort();
        names.dedup();
        for name in names {
            self.remove_instance(&name).await;
        }
    }

    /// Retire une instance de tenant (config et processus).
    pub async fn remove_instance(&self, name: &str) {
        if !crate::tenant::is_instance_name(name) {
            return;
        }
        self.configs.lock().await.remove(name);
        self.stop_server(name).await;
    }

    /// Commande `permissionRequest` de la config de ce serveur (ou de cette instance).
    pub async fn permission_request(
        &self,
        name: &str,
    ) -> Option<crate::permission_request::PermissionRequest> {
        self.configs
            .lock()
            .await
            .get(name)
            .and_then(|config| config.permission_request.clone())
    }

    pub async fn has_config(&self, name: &str) -> bool {
        self.configs.lock().await.contains_key(name)
    }

    /// Nom exact d'une instance de tenant, sinon résolution normale.
    async fn resolve_internal(&self, name: &str) -> Option<String> {
        if crate::tenant::is_instance_name(name) || is_root_instance(name) {
            return self
                .configs
                .lock()
                .await
                .contains_key(name)
                .then(|| name.to_string());
        }
        self.resolve_name(name).await
    }

    /// Serveur visé par un nom mal tapé : le seul serveur de la config à au plus deux lettres
    /// d'écart (`supabaze` → `supabase`). Aucune correction si plusieurs se ressemblent, si le
    /// nom est trop court, ou s'il désigne une instance.
    pub async fn closest_name(&self, name: &str) -> Option<String> {
        if name.chars().count() < 4
            || crate::tenant::is_instance_name(name)
            || is_root_instance(name)
        {
            return None;
        }
        let lower = name.to_lowercase();
        let configs = self.configs.lock().await;
        let close: Vec<&String> = configs
            .keys()
            .filter(|k| !crate::tenant::is_instance_name(k) && !is_root_instance(k))
            .filter(|k| edit_distance(&k.to_lowercase(), &lower) <= 2)
            .collect();
        match close.as_slice() {
            [only] => Some((*only).clone()),
            _ => None,
        }
    }

    /// Nom canonique (clé de config) d'un serveur. Utilisé aussi par le proxy pour que
    /// les permissions s'appliquent exactement au serveur qui sera appelé.
    ///
    /// Un nom venu de l'extérieur ne désigne jamais une instance de tenant (`serveur@tenant`) :
    /// celles-ci ne s'atteignent que par le routage des tenants (`resolve_instance`).
    pub async fn resolve_name(&self, name: &str) -> Option<String> {
        if crate::tenant::is_instance_name(name) || is_root_instance(name) {
            return None;
        }
        let configs = self.configs.lock().await;
        if configs.contains_key(name) {
            return Some(name.to_string());
        }
        let lower = name.to_lowercase();
        for key in configs
            .keys()
            .filter(|k| !crate::tenant::is_instance_name(k) && !is_root_instance(k))
        {
            if key.to_lowercase() == lower {
                return Some(key.clone());
            }
        }
        let normalized = lower.replace(['-', '_'], "");
        for key in configs
            .keys()
            .filter(|k| !crate::tenant::is_instance_name(k) && !is_root_instance(k))
        {
            let key_normalized = key.to_lowercase().replace(['-', '_'], "");
            if key_normalized == normalized {
                return Some(key.clone());
            }
        }
        None
    }

    pub async fn generation(&self, name: &str) -> u64 {
        let Ok(resolved) = self.tool_server(name).await else {
            return 0;
        };
        self.pool(&resolved).await.map_or(0, |p| p.generation)
    }

    async fn pool(&self, name: &str) -> Option<Arc<ServerPool>> {
        self.pools.lock().await.get(name).cloned()
    }

    /// Retire le pool de la table seulement s'il n'a pas déjà été remplacé (redémarrage concurrent).
    async fn remove_if_same(&self, name: &str, pool: &Arc<ServerPool>) -> bool {
        let mut pools = self.pools.lock().await;
        match pools.get(name) {
            Some(current) if Arc::ptr_eq(current, pool) => {
                pools.remove(name);
                true
            }
            _ => false,
        }
    }

    /// Retrait pour inactivité : comme `remove_if_same`, mais l'inactivité est revérifiée sous le
    /// verrou des pools. Un appel commencé depuis le premier contrôle garde son serveur.
    async fn remove_if_idle(&self, name: &str, pool: &Arc<ServerPool>, timeout: Duration) -> bool {
        let mut pools = self.pools.lock().await;
        match pools.get(name) {
            // Only the table and this reaper may own the pool. An exchange that has
            // acquired its pool but has not yet incremented in_flight also protects it.
            Some(current)
                if Arc::ptr_eq(current, pool)
                    && Arc::strong_count(pool) == 2
                    && !pool.busy()
                    && pool.idle_for() > timeout
                    && self.kept_alive(name, pool).is_none() =>
            {
                pools.remove(name);
                self.bump_epoch();
                true
            }
            _ => false,
        }
    }

    async fn discard(&self, name: &str, pool: &Arc<ServerPool>) {
        if self.remove_if_same(name, pool).await {
            self.bump_epoch();
            pool.kill_now().await;
        }
    }

    /// Processus à utiliser pour l'appel en cours : le serveur lui-même, ou, s'il dépend du
    /// dossier du projet, l'instance propre à ce dossier (créée au besoin, même config).
    async fn root_instance(&self, name: &str) -> String {
        let Some(root) = call_root() else {
            return name.to_string();
        };
        let mut configs = self.configs.lock().await;
        let Some(config) = configs.get(name) else {
            return name.to_string();
        };
        if is_root_instance(name) || !uses_roots(name, config) {
            return name.to_string();
        }
        let key = format!("{}#{}", name, root_tag(&root));
        if !configs.contains_key(&key) {
            let instance = config.clone();
            configs.insert(key.clone(), instance);
        }
        key
    }

    pub async fn running_definitions(&self, name: &str) -> Option<Vec<ToolDef>> {
        let pool = self.pool(name).await?;
        (!pool.revoked.load(Ordering::SeqCst)).then(|| pool.tools().definitions.clone())
    }

    /// Relit les outils d'un serveur en marche (après `notifications/tools/list_changed`) :
    /// définitions contrôlées et épinglées comme au démarrage. `None` si le serveur est arrêté.
    pub async fn refresh_tools(&self, name: &str) -> Option<Result<Vec<ToolDef>, String>> {
        let pool = self.pool(name).await?;
        let proc = pool.pick();
        let _in_flight = InFlight::enter(&proc.in_flight);
        let result = list_tools(&proc, name, pool.request_timeout_secs).await;
        if pool.revoked.load(Ordering::SeqCst) {
            return None;
        }
        Some(result.map(|definitions| {
            crate::toolguard::review(pin_key(name), &definitions);
            let tools = Arc::new(LiveTools::new(definitions));
            *pool
                .tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = tools.clone();
            tools.definitions.clone()
        }))
    }

    /// Only callers that explicitly request the entire owned list pay for a copy.
    pub async fn start_server(&self, name: &str) -> Result<Vec<ToolDef>, String> {
        Ok(self.start_pool(name).await?.tools().definitions.clone())
    }

    async fn tool_server(&self, name: &str) -> Result<String, String> {
        let resolved = self
            .resolve_internal(name)
            .await
            .ok_or_else(|| format!("Unknown server: {}", name))?;
        Ok(self.root_instance(&resolved).await)
    }

    /// Check the actual tenant/project instance, not a persisted discovery snapshot.
    pub async fn live_tool(&self, name: &str, tool: &str) -> Result<Option<ToolDef>, String> {
        let resolved = self.tool_server(name).await?;
        Ok(self
            .ensure_pool(&resolved)
            .await?
            .tools()
            .get(tool)
            .cloned())
    }

    /// Preloading can hide the state flags behind a keep-alive reason.
    /// Inspect the actual pool, including session subscriptions before the
    /// first request, without starting a new process or sharing a response.
    pub(crate) async fn allows_script_reads(&self, name: &str, live: &ToolDef) -> bool {
        let Ok(resolved) = self.tool_server(name).await else {
            return false;
        };
        let Some(pool) = self.pool(&resolved).await else {
            return false;
        };
        pool.idle_timeout.is_none()
            && !pool.revoked.load(Ordering::SeqCst)
            && !self.pending().contains_key(&resolved)
            && !pool.holds_state()
            && !pool.has_sessions()
            && !pool
                .procs
                .iter()
                .any(|proc| proc.session_events.load(Ordering::SeqCst))
            && pool.tools().get(&live.name) == Some(live)
    }

    // Bind this private read to a local stdio process, never an HTTP endpoint, alias or
    // tenant override. Reject stale generations and bypass caches, jobs and response logging.
    pub async fn check_vault_pin(&self, expected: &str) -> Result<(), VaultUnavailable> {
        let command = {
            let configs = self.configs.lock().await;
            let config = configs.get("localvault").ok_or(VaultUnavailable)?;
            if !trusted_vault_shape(config) {
                return Err(VaultUnavailable);
            }
            config.command.clone()
        };
        let actual = tokio::task::spawn_blocking(move || vault_digest(&command))
            .await
            .map_err(|_| VaultUnavailable)?;
        if actual.as_deref() != Some(expected) {
            return Err(VaultUnavailable);
        }
        Ok(())
    }

    pub async fn private_vault_read(
        &self,
        expected: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, VaultUnavailable> {
        self.check_vault_pin(expected).await?;
        let pool = self.pool("localvault").await.ok_or(VaultUnavailable)?;
        if pool.vault_hash.as_deref() != Some(expected)
            || self
                .deferred
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key("localvault")
            || crate::toolguard::quarantined("localvault", "get_item").is_some()
        {
            return Err(VaultUnavailable);
        }
        self.budgeted_exchange(
            "localvault",
            &pool,
            serde_json::json!({"name":"get_item","arguments":args}),
        )
        .await
        .map_err(|_| VaultUnavailable)
    }

    async fn start_pool(&self, name: &str) -> Result<Arc<ServerPool>, String> {
        let resolved = self
            .resolve_internal(name)
            .await
            .ok_or_else(|| format!("Unknown server: {}", name))?;
        self.ensure_pool(&resolved).await
    }

    /// The caller has already resolved the exact process name.
    async fn ensure_pool(&self, name: &str) -> Result<Arc<ServerPool>, String> {
        if let Some(pool) = self.pool(name).await {
            if pool.revoked.load(Ordering::SeqCst) {
                return Err("Server permissions changed. No call was sent.".into());
            }
            pool.touch();
            return Ok(pool);
        }

        let gate = self.start_gate(name).await;
        let mut last_failure = gate.lock().await;
        if let Some(pool) = self.pool(name).await {
            if pool.revoked.load(Ordering::SeqCst) {
                return Err("Server permissions changed. No call was sent.".into());
            }
            pool.touch();
            return Ok(pool);
        }
        if let Some((at, error)) = last_failure.as_ref() {
            let cooldown = if requires_intervention(error) {
                Duration::from_secs(300)
            } else {
                START_FAILURE_MEMORY
            };
            if at.elapsed() < cooldown {
                return Err(error.clone());
            }
        }

        const MAX_RETRIES: u32 = 3;
        const BACKOFF_MS: [u64; 3] = [500, 1000, 2000];
        let mut last_error = String::new();

        for attempt in 0..MAX_RETRIES {
            if attempt > 0 {
                let delay = BACKOFF_MS
                    .get(attempt as usize - 1)
                    .copied()
                    .unwrap_or(2000);
                eprintln!(
                    "[McpHub][RETRY] {} attempt {}/{} (backoff {}ms)",
                    name,
                    attempt + 1,
                    MAX_RETRIES,
                    delay
                );
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }

            match self.try_start_pool(name, None).await {
                Ok(pool) => {
                    *last_failure = None;
                    return Ok(pool);
                }
                Err(e) => {
                    last_error = e;
                    // Un refus d'authentification ou un programme introuvable ne se repare pas en
                    // reessayant : l'agent a la reponse tout de suite au lieu d'attendre 3,5 s.
                    if is_permanent_start_error(&last_error) {
                        eprintln!(
                            "[McpHub][WARN] {} failed: {} (not retried: needs a fix, not time)",
                            name, last_error
                        );
                        let error = format!("{} (not retried)", last_error);
                        *last_failure = Some((Instant::now(), error.clone()));
                        return Err(error);
                    }
                    if attempt < MAX_RETRIES - 1 {
                        eprintln!(
                            "[McpHub][WARN] {} failed: {} — retrying...",
                            name, last_error
                        );
                    }
                }
            }
        }

        let error = format!("{} (after {} attempts)", last_error, MAX_RETRIES);
        *last_failure = Some((Instant::now(), error.clone()));
        Err(error)
    }

    async fn try_start_pool(
        &self,
        name: &str,
        expected: Option<&Arc<ServerPool>>,
    ) -> Result<Arc<ServerPool>, String> {
        let config = {
            let configs = self.configs.lock().await;
            configs
                .get(name)
                .ok_or_else(|| format!("Unknown server: {}", name))?
                .clone()
        };
        let request_timeout_secs = config
            .request_timeout_secs
            .unwrap_or(self.request_timeout_secs)
            .max(1);

        let vault_hash = if name == "localvault" && trusted_vault_shape(&config) {
            let command = config.command.clone();
            tokio::task::spawn_blocking(move || vault_digest(&command))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let pool_size = config.pool.max(1);
        let mut procs: Vec<Arc<Instance>> = Vec::new();
        let mut handles = Vec::new();
        let mut first_tools = Vec::new();

        let revoked = Arc::new(AtomicBool::new(true));
        let mut initial_offer = serde_json::Value::Null;
        for i in 0..pool_size {
            match start_instance(
                name,
                &config,
                i,
                pool_size,
                request_timeout_secs,
                revoked.clone(),
            )
            .await
            {
                Ok((proc, handle, tools, offer)) => {
                    if let Some(old) = expected {
                        if !old.accepts_catalog(name, &tools) {
                            proc.kill().await;
                            for p in &procs {
                                p.kill().await;
                            }
                            return Err("Replacement catalog changed or was refused".into());
                        }
                    } else {
                        crate::toolguard::review(pin_key(name), &tools);
                    }
                    if i == 0 {
                        initial_offer = offer;
                        first_tools = tools;
                    }
                    procs.push(Arc::new(proc));
                    handles.push(handle);
                }
                Err(e) => {
                    for p in &procs {
                        p.kill().await;
                    }
                    return Err(e);
                }
            }
        }

        let pool = Arc::new(ServerPool {
            revoked: revoked.clone(),
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            vault_hash,
            procs,
            handles,
            tools: std::sync::Mutex::new(Arc::new(LiveTools::new(first_tools))),
            request_timeout_secs,
            next_idx: AtomicUsize::new(0),
            last_used_ms: AtomicU64::new(now_ms()),
            hot_until_ms: AtomicU64::new(0),
            idle_timeout: config.idle_timeout,
            sessions: std::sync::Mutex::new(HashSet::new()),
        });

        // La config a pu être retirée (instance de tenant supprimée) ou changée (secret modifié)
        // pendant le démarrage : vérifié sous le verrou des configs, jamais un pool lancé avec
        // une config périmée dans la table.
        // A running call can still acquire state. Publish only after a stable idle boundary.
        if let Some(old) = expected {
            old.drain(Duration::from_secs(3)).await;
        }
        let ready = {
            let configs = self.configs.lock().await;
            let mut pools = self.pools.lock().await;
            let valid = match expected {
                Some(old) => {
                    pools.get(name).is_some_and(|p| Arc::ptr_eq(p, old))
                        && self.parallel(name, &config, old)
                        && !pool.stateful()
                        && old.accepts_catalog(name, &pool.tools().definitions)
                }
                None => !pools.contains_key(name),
            };
            let can_swap = valid
                && configs.get(name) == Some(&config)
                && expected.is_none_or(|old| {
                    old.revoked.store(true, Ordering::SeqCst);
                    if old.busy() || old.stateful() {
                        old.revoked.store(false, Ordering::SeqCst);
                        return false;
                    }
                    true
                });
            if can_swap {
                pool.revoked.store(false, Ordering::SeqCst);
                if let Some(previous) = pools.insert(name.to_owned(), pool.clone()) {
                    previous.revoked.store(true, Ordering::SeqCst);
                    self.bump_epoch();
                    tokio::spawn(async move {
                        while previous.busy() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        previous.kill_now().await;
                    });
                }
                true
            } else {
                false
            }
        };
        if !ready {
            pool.kill_now().await;
            return Err(format!(
                "{name}: stale generation or configuration changed during startup"
            ));
        }
        let server = name.to_owned();
        tokio::task::spawn_blocking(move || {
            let init = serde_json::json!({"capabilities":{"experimental":{(crate::guardrails::OFFER_KEY):initial_offer}}});
            crate::guardrails::sync_from_init(&server, &init, &revoked)
        });
        notify_tools_changed(name, false);
        Ok(pool)
    }

    /// Un échange sur une instance du pool, sous une seule échéance qui couvre aussi
    /// l'attente de l'écriture (stdin d'un processus local qui ne lit plus).
    async fn exchange(
        &self,
        pool: &ServerPool,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, CallError> {
        pool.touch();
        let instance = pool.pick();
        let _in_flight = InFlight::enter(&instance.in_flight);
        if pool.revoked.load(Ordering::SeqCst) {
            return Err(CallError::Busy(
                "Server generation retired before dispatch".into(),
            ));
        }
        if method == "tools/call" {
            // A reload can change the transport after the config check.
            if matches!(&instance.link, Link::Http(_)) && params["_meta"].get(COURLY_META).is_some()
            {
                return Err(CallError::Busy("Courly requires a local process.".into()));
            }
            pool.note_tool_use(now_ms());
            if let Some(root) = call_root() {
                instance.note_root(&root).await;
            }
        }
        let secs = pool.request_timeout_secs;
        let state = SendState::new();
        let outcome = tokio::time::timeout(
            Duration::from_secs(secs),
            instance.interactive_request(method, params, &state, &pool.revoked),
        )
        .await;
        pool.touch();
        match outcome {
            Ok(result) => result,
            Err(_) if state.abandon() => Err(CallError::Busy(format!(
                "Timeout: server busy for {}s, request not sent",
                secs
            ))),
            Err(_) => Err(CallError::NoReply(format!(
                "Timeout: server did not respond within {}s",
                secs
            ))),
        }
    }

    /// Serveurs dont la configuration permet de relayer les skills (`serveSkills`), triés. Les
    /// instances de tenant n'en font pas partie : leurs consignes ne vont qu'au tenant.
    pub async fn skill_servers(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .configs
            .lock()
            .await
            .iter()
            .filter(|(_, config)| config.serve_skills && config.tenant.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }

    /// Démarre le serveur s'il ne tourne pas et dit s'il a déclaré l'extension des skills.
    pub async fn offers_skills(&self, server_name: &str) -> Result<bool, String> {
        let pool = self.start_pool(server_name).await?;
        Ok(pool
            .procs
            .iter()
            .any(|p| p.offers_skills.load(Ordering::SeqCst)))
    }

    /// Méthodes de lecture (prompts/get, resources/read, ping) : un nouvel essai après une
    /// coupure est sans effet de bord.
    pub async fn call_method(
        &self,
        server_name: &str,
        method: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let resolved = self
            .resolve_internal(server_name)
            .await
            .ok_or_else(|| format!("Unknown server: {}", server_name))?;
        let server_name = resolved.as_str();

        // Authorized reads can be the first request after idle eviction.
        // A diagnostic ping must not start a server just to measure it.
        let pool = match method {
            "prompts/get" | "resources/read" | "skills/list" => {
                self.ensure_pool(server_name).await?
            }
            _ => self
                .pool(server_name)
                .await
                .ok_or_else(|| format!("Server not running: {}", server_name))?,
        };

        match self.exchange(&pool, method, arguments.clone()).await {
            Err(CallError::Dead(e)) | Err(CallError::Lost(e)) => {
                eprintln!(
                    "[McpHub][WARN] Connection error on '{}': {}. Retrying...",
                    server_name, e
                );
                self.discard(server_name, &pool).await;
                let pool = self.ensure_pool(server_name).await?;
                self.exchange(&pool, method, arguments)
                    .await
                    .map_err(CallError::into_message)
            }
            other => other.map_err(CallError::into_message),
        }
    }

    /// Appel d'outil. Jamais rejoué une fois transmis : seule une écriture impossible (rien n'a
    /// été reçu) autorise un redémarrage suivi d'un nouvel essai.
    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.call_tool_with_login(server_name, tool_name, arguments, None)
            .await
    }

    pub(crate) async fn call_tool_with_login(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: serde_json::Value,
        login: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let resolved = self.tool_server(server_name).await?;
        let server_name = resolved.as_str();

        let queued = std::time::Instant::now();
        let _permits = if let Some(queues) = &self.admission {
            let caller = call_session();
            let waiting = queues.acquire(
                server_name,
                caller.as_ref().map(|session| session.id.as_str()),
            );
            Some(
                tokio::time::timeout(Duration::from_secs(self.request_timeout_secs), waiting)
                    .await
                    .map_err(|_| format!("Queue full for {server_name}: request was not sent"))?,
            )
        } else {
            None
        };
        crate::call_trace::elapsed(crate::call_trace::Phase::Queue, queued);
        let startup = std::time::Instant::now();
        let pool = self.ensure_pool(server_name).await?;
        crate::call_trace::elapsed(crate::call_trace::Phase::Startup, startup);
        // Le processus servi (instance de dossier ou de tenant) a pu démarrer à l'instant et
        // annoncer une autre définition que celle contrôlée par le proxy : re-contrôle avant
        // l'envoi, toujours.
        if let Some(reason) = crate::toolguard::quarantined(pin_key(server_name), tool_name) {
            return Err(format!(
                "Bloque par McpHub : outil {} de {} en quarantaine ({}). Rien n'a ete execute.",
                tool_name,
                pin_key(server_name),
                reason
            ));
        }
        let mut params = serde_json::json!({ "name": tool_name });
        params["arguments"] = arguments;
        let (remote, sandbox) = {
            let configs = self.configs.lock().await;
            let config = configs.get(server_name);
            (
                config.is_some_and(|config| leaves_this_machine(config.url.as_deref())),
                config.and_then(|config| config.sandbox.clone()),
            )
        };
        if let Some(meta) = call_meta(remote) {
            params["_meta"] = meta;
        }
        if !remote
            && pin_key(server_name).eq_ignore_ascii_case("rocketwright")
            && call_session().is_some()
        {
            params["_meta"][crate::navigation::META] = serde_json::json!(1);
        }
        let private_handoff = login.is_some();
        if let Some(login) = login {
            if remote
                || pin_key(server_name) != "rocketwright"
                || tool_name != "fl_mail_code"
                || call_session().is_none()
                || !self
                    .configs
                    .lock()
                    .await
                    .get(server_name)
                    .is_some_and(|c| c.url.is_none())
            {
                return Err("Courly requires the local Rocketwright process.".into());
            }
            params["_meta"][COURLY_META] = login;
        }
        let session = call_session().filter(|_| !remote);
        if let Some(session) = &session {
            pool.note_session(session);
        }

        let waiting = tool_name == "fl_show"
            && params
                .pointer("/arguments/wait")
                .and_then(|v| v.as_f64())
                .is_some_and(|s| s > 0.0);
        let exchange = std::time::Instant::now();
        // Approval applies to a single dispatch, never to a replacement process.
        let retry = (!private_handoff).then(|| params.clone());
        let outcome = match self.budgeted_exchange(server_name, &pool, params).await {
            Ok(result) => Ok(result),
            Err(CallError::Dead(e)) => {
                let Some(params) = retry else {
                    self.discard(server_name, &pool).await;
                    return Err(format!(
                        "{NOT_SENT} Courly sign-in interrupted. A new approval is required."
                    ));
                };
                eprintln!(
                    "[McpHub][WARN] '{}' unreachable before sending ({}): restarting, then one new attempt",
                    server_name, e
                );
                self.discard(server_name, &pool).await;
                let pool = self.ensure_pool(server_name).await?;
                // Le serveur relancé a pu changer ses définitions : re-contrôle avant l'envoi.
                if let Some(reason) = crate::toolguard::quarantined(pin_key(server_name), tool_name)
                {
                    return Err(format!(
                        "Bloque par McpHub apres redemarrage de {} : outil {} en quarantaine ({})",
                        server_name, tool_name, reason
                    ));
                }
                if let Some(session) = &session {
                    pool.note_session(session);
                }
                self.budgeted_exchange(server_name, &pool, params)
                    .await
                    .map_err(|e| self.describe_tool_error(server_name, tool_name, e))
            }
            Err(e) => {
                if matches!(e, CallError::Lost(_)) {
                    // Processus perdu : redémarré au prochain appel, l'appel courant n'est pas rejoué.
                    self.discard(server_name, &pool).await;
                }
                Err(self.describe_tool_error(server_name, tool_name, e))
            }
        };
        crate::call_trace::elapsed(
            if waiting {
                crate::call_trace::Phase::Human
            } else {
                crate::call_trace::Phase::Exchange
            },
            exchange,
        );
        match sandbox.as_ref().filter(|_| crate::sandbox::active()) {
            Some(spec) => explain_sandbox_denial(spec, base_server(server_name), outcome),
            None => outcome,
        }
    }

    async fn budgeted_exchange(
        &self,
        server: &str,
        pool: &ServerPool,
        params: serde_json::Value,
    ) -> Reply {
        let private_value = params["_meta"]
            .get(COURLY_META)
            .map(|login| {
                login["value"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| CallError::Busy("Invalid Courly handoff.".into()))
            })
            .transpose()?;
        let ticket = crate::budget::reserve(server, &params)
            .await
            .map_err(CallError::Server)?;
        let outcome = self.exchange(pool, "tools/call", params).await;
        if let Some(ticket) = ticket {
            ticket
                .settle(match &outcome {
                    Ok(_) => "estimated",
                    Err(CallError::Dead(_) | CallError::Busy(_)) => "released",
                    Err(_) => "unknown",
                })
                .await;
        }
        if let Some(value) = private_value {
            return protect_login_reply(outcome, &value);
        }
        if let Some(session) = crate::forms::active() {
            match &outcome {
                Ok(value) if session.reflects(value) => {
                    return Err(CallError::Server("Private form result withheld".into()))
                }
                Err(CallError::Server(_)) => {
                    return Err(CallError::Server("Interactive request failed".into()))
                }
                _ => {}
            }
        }
        outcome
    }

    fn describe_tool_error(&self, server: &str, tool: &str, e: CallError) -> String {
        match e {
            CallError::Lost(detail) | CallError::NoReply(detail) => format!(
                "{} {}/{} : la requete a ete transmise mais aucune reponse n'est arrivee ({}). \
                 L'outil a pu s'executer : verifier l'etat avant de relancer.",
                UNKNOWN_OUTCOME, server, tool, detail
            ),
            CallError::Dead(detail) | CallError::Busy(detail) => format!(
                "{} {}/{} : rien n'a ete execute ({}). Relancer est sans risque.",
                NOT_SENT, server, tool, detail
            ),
            CallError::Server(detail) => detail,
        }
    }

    /// Une conversation est terminée : chaque serveur local qu'elle a appelé, et qui l'a demandé,
    /// l'apprend. Il peut alors libérer ce qu'il gardait pour elle (onglets, shell, fichiers).
    pub async fn session_closed(&self, session: &CallSession) {
        for (name, pool) in self.snapshot().await {
            if !pool.forget_session(&session.id) {
                continue;
            }
            for instance in &pool.procs {
                if !instance.session_events.load(Ordering::SeqCst) {
                    continue;
                }
                if let Err(e) = instance
                    .notify(SESSION_CLOSED_NOTIFICATION, session.to_json())
                    .await
                {
                    eprintln!(
                        "[McpHub][WARN] {} : fin de conversation non transmise ({})",
                        name, e
                    );
                }
            }
        }
    }

    /// The process groups of each running local server (one per instance of its pool): a remote
    /// server has none. Read by the resource counter.
    pub async fn process_groups(&self) -> Vec<(String, Vec<u32>)> {
        self.pools
            .lock()
            .await
            .iter()
            .map(|(name, pool)| (name.clone(), pool.process_groups().collect()))
            .collect()
    }

    pub async fn clear_start_failure(&self, name: &str) {
        let gate = self.start_gate(name).await;
        gate.lock().await.take();
    }

    pub async fn is_running(&self, name: &str) -> bool {
        self.pools.lock().await.contains_key(name)
    }

    pub async fn stop_server(&self, name: &str) {
        let removed = self.pools.lock().await.remove(name);
        if let Some(pool) = removed {
            pool.revoked.store(true, Ordering::SeqCst);
            self.bump_epoch();
            wait_calls(name, &pool).await;
            pool.kill_now().await;
            eprintln!("[McpHub][INFO] Stopped server: {}", name);
        }
    }

    pub async fn stop_all(&self) {
        let drained: Vec<(String, Arc<ServerPool>)> = self.pools.lock().await.drain().collect();
        self.bump_epoch();
        // Tous ensemble : l'arrêt du démon attend STOP_DRAIN_MAX au plus, pas une fois par serveur.
        let start = Instant::now();
        for (name, pool) in drained.iter().filter(|(_, pool)| pool.busy()) {
            eprintln!(
                "[McpHub][INFO] {name}: waiting for its calls in progress before stopping it"
            );
            let left = STOP_DRAIN_MAX.saturating_sub(start.elapsed());
            if !pool.drain(left).await {
                eprintln!("[McpHub][WARN] {name}: calls still running, stopped anyway");
            }
        }
        for (name, pool) in drained {
            pool.kill_now().await;
            eprintln!("[McpHub][INFO] Stopped server: {}", name);
        }
    }

    async fn snapshot(&self) -> Vec<(String, Arc<ServerPool>)> {
        self.pools
            .lock()
            .await
            .iter()
            .map(|(name, pool)| (name.clone(), pool.clone()))
            .collect()
    }

    pub async fn request_all_running(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Vec<(String, Result<serde_json::Value, String>)> {
        let mut results = Vec::new();
        for (name, pool) in self.snapshot().await {
            let res = self
                .exchange(&pool, method, params.clone())
                .await
                .map_err(CallError::into_message);
            results.push((name, res));
        }
        results
    }

    /// Serveurs à ne jamais arrêter pour inactivité : ceux que l'utilisateur a demandé de
    /// préchauffer. Les arrêter après une pause les ferait redémarrer à froid à l'appel suivant.
    pub fn set_keep_warm(&self, names: impl IntoIterator<Item = String>) {
        *self.keep_warm.write().unwrap_or_else(|e| e.into_inner()) = names.into_iter().collect();
    }

    /// Après un rechargement de configuration : oublie les serveurs qui n'existent plus.
    pub fn retain_keep_warm(&self, keep: impl Fn(&str) -> bool) {
        self.keep_warm
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|name| keep(name));
    }

    fn kept_warm(&self, name: &str) -> bool {
        self.keep_warm
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(name)
    }

    /// Pourquoi ce serveur en marche échappe à l'arrêt d'inactivité, s'il y échappe.
    fn kept_alive(&self, name: &str, pool: &ServerPool) -> Option<&'static str> {
        use crate::config::IdleTimeout;
        match pool.idle_timeout {
            Some(IdleTimeout::Never) => Some("idleTimeout: false"),
            // Un délai écrit pour ce serveur est le choix de l'utilisateur : il l'emporte sur ce
            // que le serveur déclare et sur le préchauffage.
            Some(IdleTimeout::AfterSecs(_)) => None,
            None if self.kept_warm(name) => Some("preloaded"),
            None if pool.holds_state() => Some("holds state"),
            None if pool.has_sessions() => Some("active session"),
            None => None,
        }
    }

    /// Pour `mcphub_status` : la raison pour laquelle ce serveur n'est pas arrêté pour inactivité.
    pub async fn kept_alive_reason(&self, name: &str) -> Option<&'static str> {
        let pool = self.pools.lock().await.get(name).cloned()?;
        if self.pending().get(name) == Some(&pool.generation) {
            return Some(if pool.revoked.load(Ordering::SeqCst) {
                "reload pending: draining revoked generation"
            } else if pool.busy() {
                "reload pending: active call"
            } else {
                "reload pending: active state"
            });
        }
        self.kept_alive(name, &pool)
    }

    /// Arrête les serveurs inactifs. Un serveur occupé (appel plus long que le délai
    /// d'inactivité) n'est jamais considéré comme inactif ; un serveur gardé au chaud, un serveur
    /// qui déclare garder un état et un serveur réglé sur `idleTimeout: false` non plus.
    pub async fn reap_idle(&self) {
        self.restart_deferred().await;
        for (name, pool) in self.snapshot().await {
            let timeout = match pool.idle_timeout {
                Some(crate::config::IdleTimeout::AfterSecs(secs)) => Duration::from_secs(secs),
                _ => Duration::from_millis(self.idle_timeout_ms),
            };
            if pool.idle_for() <= timeout || pool.busy() || self.kept_alive(&name, &pool).is_some()
            {
                continue;
            }
            if self.remove_if_idle(&name, &pool, timeout).await {
                pool.kill_now().await;
                eprintln!("[McpHub][INFO] Idle-stopped server: {}", name);
            }
        }
        if let Some(pressure) = crate::resources::memory_pressure() {
            self.reap_under_pressure(pressure).await;
        }
    }

    /// Contrôle de santé sans verrou global : une instance occupée par un appel est vivante,
    /// elle n'est pas pingée (et ne bloque plus les autres serveurs).
    pub async fn health_check(&self) -> Vec<(String, String)> {
        let mut dead_servers: Vec<(String, String)> = Vec::new();

        for (name, pool) in self.snapshot().await {
            let mut reason: Option<String> = None;
            let mut exited = false;

            for instance in &pool.procs {
                if instance.busy() {
                    continue;
                }
                if let Link::Stdio(proc) = &instance.link {
                    match proc.exited().await {
                        Ok(Some(status)) => {
                            exited = true;
                            reason = Some(format!("Process exited: {}", status));
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            reason = Some(format!("Process check failed: {}", e));
                            break;
                        }
                    }
                }

                // Le ping n'est pas compté comme un appel : il ne doit pas faire passer le
                // serveur pour occupé auprès de l'arrêt sur inactivité.
                let state = SendState::new();
                let ping_result = tokio::time::timeout(
                    Duration::from_secs(5),
                    instance.request("ping", serde_json::json!({}), &state),
                )
                .await;

                match ping_result {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        reason = Some(format!("Ping error: {}", e.into_message()));
                        break;
                    }
                    // Un appel arrivé pendant le ping occupe le serveur : il est vivant.
                    Err(_) if instance.busy() => {}
                    Err(_) => {
                        reason = Some("Ping timeout (5s)".to_string());
                        break;
                    }
                }
            }

            if let Some(reason) = reason {
                let gate = self.start_gate(&name).await;
                let _guard = gate.lock().await;
                if pool.busy() || (!exited && (pool.has_sessions() || pool.holds_state())) {
                    continue;
                }
                if self.remove_if_same(&name, &pool).await {
                    pool.revoked.store(true, Ordering::SeqCst);
                    self.bump_epoch();
                    while pool.busy() {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    pool.kill_now().await;
                    dead_servers.push((name, reason));
                }
            }
        }

        dead_servers
    }
}

/// Lance une instance, l'initialise et lit ses outils. En cas d'échec, le processus (et ses
/// descendants) est tué avant de rendre l'erreur : aucun orphelin.
async fn start_instance(
    name: &str,
    config: &ServerConfig,
    index: usize,
    pool_size: usize,
    request_timeout_secs: u64,
    revoked: Arc<AtomicBool>,
) -> Result<(Instance, KillHandle, Vec<ToolDef>, serde_json::Value), String> {
    let start = Instant::now();
    if pool_size > 1 {
        eprintln!(
            "[McpHub][INFO] Starting server: {} (instance {}/{})",
            name,
            index + 1,
            pool_size
        );
    } else {
        eprintln!("[McpHub][INFO] Starting server: {}", name);
    }

    let (link, handle) = if let Some(url) = &config.url {
        if index == 0 {
            eprintln!("[McpHub][INFO] {} : serveur distant {}", name, url);
        }
        let remote = Arc::new(crate::remote::RemoteClient::new(
            name,
            url,
            &config.headers,
            config.oauth,
        ));
        (Link::Http(remote.clone()), KillHandle::Remote(remote))
    } else {
        if index == 0 && config.sandbox.is_some() {
            eprintln!(
                "[McpHub][SANDBOX] {} : isole ({:?})",
                name,
                config.sandbox.as_ref().map(|s| s.mode)
            );
        }
        let mut cmd = local_command(name, config)?;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(child_stderr(name));
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn {}: {}", name, e))?;
        let pid = child.id().ok_or("No pid")?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            kill_group(pid);
            return Err("No stdio".into());
        };
        (
            Link::Stdio(Box::new(StdioProcess::start(
                name, child, stdin, stdout, config, revoked,
            ))),
            KillHandle::Pid(pid),
        )
    };

    let proc = Instance::new(link);

    match initialize(&proc, name, index, request_timeout_secs, config).await {
        Ok((tools, offer)) => {
            if index == 0 {
                eprintln!(
                    "[McpHub][INFO] Server '{}' ready: {} tools in {:.0}ms",
                    name,
                    tools.len(),
                    start.elapsed().as_secs_f64() * 1000.0
                );
            }
            Ok((proc, handle, tools, offer))
        }
        Err(e) => {
            proc.kill().await;
            Err(e)
        }
    }
}

/// Ce que McpHub annonce à un serveur à l'`initialize`. Un serveur local y lit, sous
/// `experimental`, ce que ce hub sait faire pour lui : entendre qu'il garde un état
/// (`STATE_NOTIFICATION`) et ouvrir les applications de sa liste `launch`. Rien de cela pour un
/// serveur distant : la liste des applications de cette machine ne sort pas vers un tiers.
fn client_capabilities(config: &ServerConfig) -> serde_json::Value {
    // Les racines : le dossier de la session de chaque appel (`roots/list`, `_meta`).
    let mut capabilities = serde_json::json!({ "roots": { "listChanged": true } });
    if config.url.is_none() {
        let mut experimental = serde_json::json!({
            "com.soflution.mcphub/state": {},
            SESSION_META: { "closed": true },
        });
        if !config.launch.is_empty() {
            // L'identifiant à demander et l'application qu'il ouvre : le serveur retrouve ainsi
            // l'entrée du navigateur qu'il veut, sans convention de nommage.
            experimental[crate::launcher::LAUNCH_METHOD] = serde_json::json!({
                "apps": config
                    .launch
                    .iter()
                    .map(|(id, entry)| serde_json::json!({ "id": id, "app": entry.app }))
                    .collect::<Vec<_>>()
            });
        }
        if !config.vault_write.is_empty() || !config.vault_read.is_empty() {
            // Les noms que le serveur peut créer, et ceux qu'il peut relire : il sait d'avance ce
            // que McpHub acceptera.
            let mut vault = serde_json::json!({
                "names": config
                    .vault_write
                    .iter()
                    .map(crate::vault_bridge::NamePattern::text)
                    .collect::<Vec<_>>()
            });
            if !config.vault_read.is_empty() {
                vault["read"] = serde_json::json!(config
                    .vault_read
                    .iter()
                    .map(crate::vault_bridge::NamePattern::text)
                    .collect::<Vec<_>>());
            }
            experimental[crate::vault_bridge::VAULT_METHOD] = vault;
        }
        capabilities["experimental"] = experimental;
    }
    if config.serve_skills {
        // Avant la révision 2026-07-28, une extension se négocie par ce champ de l'`initialize`.
        capabilities["extensions"] = serde_json::json!({ SKILLS_EXTENSION: {} });
    }
    capabilities
}

/// Extension MCP des skills (SEP-2640) : `skills/list`, puis `resources/read` sur leurs fichiers.
pub const SKILLS_EXTENSION: &str = "io.modelcontextprotocol/skills";

/// Le serveur annonce l'extension des skills dans sa réponse à l'`initialize`.
fn declares_skills(init_result: &serde_json::Value) -> bool {
    init_result
        .pointer("/capabilities/extensions")
        .and_then(|extensions| extensions.get(SKILLS_EXTENSION))
        .is_some_and(|value| !value.is_null() && value.as_bool() != Some(false))
}

async fn initialize(
    proc: &Instance,
    name: &str,
    index: usize,
    request_timeout_secs: u64,
    config: &ServerConfig,
) -> Result<(Vec<ToolDef>, serde_json::Value), String> {
    let mut capabilities = client_capabilities(config);
    if crate::forms::enabled(name) {
        capabilities["elicitation"] = serde_json::json!({"form":{}});
    }
    let init_result = send_request(
        proc,
        "initialize",
        serde_json::json!({
            "protocolVersion": crate::protocol::LATEST_PROTOCOL_VERSION,
            "capabilities": capabilities,
            "clientInfo": { "name": "McpHub", "version": env!("CARGO_PKG_VERSION") }
        }),
        request_timeout_secs,
    )
    .await?;

    if let Some(pv) = init_result.get("protocolVersion").and_then(|v| v.as_str()) {
        if index == 0 {
            if crate::protocol::SUPPORTED_PROTOCOL_VERSIONS.contains(&pv) {
                eprintln!(
                    "[McpHub][INFO] Server '{}' negotiated protocol: {}",
                    name, pv
                );
            } else {
                eprintln!(
                    "[McpHub][WARN] Server '{}' answered with protocol {} that McpHub does not implement; tools/list and tools/call are attempted anyway",
                    name, pv
                );
            }
        }
    }

    // Un serveur local qui déclare cette clé veut apprendre la fin des conversations qui l'appellent.
    let wants_session_events = config.url.is_none()
        && init_result
            .get("capabilities")
            .and_then(|c| c.get("experimental"))
            .and_then(|e| e.get(SESSION_META))
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
    proc.session_events
        .store(wants_session_events, Ordering::SeqCst);
    proc.offers_skills.store(
        config.serve_skills && declares_skills(&init_result),
        Ordering::SeqCst,
    );
    // Stage only the offered rules. Startup failure must never edit the active configuration.
    let offer = init_result["capabilities"]["experimental"][crate::guardrails::OFFER_KEY].clone();
    proc.notify("notifications/initialized", serde_json::json!({}))
        .await?;
    let tools = list_tools(proc, name, request_timeout_secs).await?;
    Ok((tools, offer))
}

/// Lit `tools/list` (paginé, nextCursor) puis épingle et contrôle les définitions annoncées.
async fn list_tools(
    proc: &Instance,
    name: &str,
    request_timeout_secs: u64,
) -> Result<Vec<ToolDef>, String> {
    let mut tools: Vec<ToolDef> = Vec::new();
    let mut cursor: Option<String> = None;
    for _page in 0..50 {
        let params = match &cursor {
            Some(c) => serde_json::json!({ "cursor": c }),
            None => serde_json::json!({}),
        };
        let mut tools_result =
            send_request(proc, "tools/list", params, request_timeout_secs).await?;
        if let Some(serde_json::Value::Array(arr)) = tools_result.get_mut("tools") {
            for t in arr {
                // Un outil mal formé n'empêche plus de lire les autres.
                match serde_json::from_value::<ToolDef>(t.take()) {
                    Ok(def) => tools.push(def),
                    Err(e) => eprintln!(
                        "[McpHub][WARN] {} : outil ignore (definition invalide : {})",
                        name, e
                    ),
                }
            }
        }
        cursor = tools_result
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .filter(|c| !c.is_empty())
            .map(String::from);
        if cursor.is_none() {
            break;
        }
    }

    Ok(tools)
}

async fn send_request(
    proc: &Instance,
    method: &str,
    params: serde_json::Value,
    timeout_secs: u64,
) -> Result<serde_json::Value, String> {
    let state = SendState::new();
    match tokio::time::timeout(
        Duration::from_secs(timeout_secs.max(1)),
        proc.request(method, params, &state),
    )
    .await
    {
        Ok(result) => result.map_err(CallError::into_message),
        Err(_) => Err(format!(
            "Timeout: server did not respond within {}s",
            timeout_secs.max(1)
        )),
    }
}

/// Un serveur isolé qui échoue sur un refus du système (`EPERM`) ne sait pas que le bac à sable
/// de McpHub en est la cause, et l'agent encore moins : l'erreur d'un tel appel est complétée par
/// une ligne qui le dit et nomme le réglage à changer. L'erreur du serveur reste entière, devant.
fn explain_sandbox_denial(
    spec: &crate::sandbox::SandboxSpec,
    server: &str,
    outcome: Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    match outcome {
        Err(error) => Err(
            match crate::sandbox::denial_hint(spec, server, &error, &home) {
                Some(hint) => format!("{}\n{}", error, hint),
                None => error,
            },
        ),
        Ok(mut result) => {
            if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
                let text = result
                    .get("content")
                    .and_then(|c| c.as_array())
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if let Some(hint) = crate::sandbox::denial_hint(spec, server, &text, &home) {
                    if let Some(content) = result.get_mut("content").and_then(|c| c.as_array_mut())
                    {
                        content.push(serde_json::json!({ "type": "text", "text": hint }));
                    }
                }
            }
            Ok(result)
        }
    }
}

/// Réponse à une requête que le serveur adresse à McpHub : `ping`, `roots/list` (le dossier de la
/// session du dernier appel) ; sampling et elicitation refusés. Sans réponse, le serveur attendrait
/// jusqu'à son propre délai.
async fn answer_server_request(
    shared: Arc<StdioShared>,
    inactive: bool,
    id: serde_json::Value,
    method: String,
    params: serde_json::Value,
) {
    let privileged = matches!(
        method.as_str(),
        crate::vault_bridge::VAULT_READ_METHOD
            | crate::vault_bridge::VAULT_METHOD
            | crate::launcher::LAUNCH_METHOD
    );
    let refused = || serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"Inactive server generation"}});
    let reply = if privileged && (inactive || shared.revoked.load(Ordering::SeqCst)) {
        refused()
    } else if method == "ping" {
        serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} })
    } else if method == "roots/list" {
        let key = base_server(&shared.server_name).to_string();
        if roots_servers().insert(key.clone()) {
            eprintln!("[McpHub][INFO] {} demande son dossier (roots/list) : une instance par projet desormais", key);
        }
        let root = shared
            .root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "roots": roots_value(root.as_deref()) } })
    } else if method == crate::vault_bridge::VAULT_READ_METHOD {
        match shared.vault.handle_read(&shared.server_name, &params).await {
            Ok(result) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message }
            }),
        }
    } else if method == crate::vault_bridge::VAULT_METHOD {
        match shared.vault.handle(&shared.server_name, &params).await {
            Ok(result) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message }
            }),
        }
    } else if method == crate::launcher::LAUNCH_METHOD {
        match shared.launcher.handle(&shared.server_name, &params).await {
            Ok(result) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message }
            }),
        }
    } else {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("McpHub ne prend pas en charge {}", method) }
        })
    };
    let reply = if privileged && shared.revoked.load(Ordering::SeqCst) {
        refused()
    } else {
        reply
    };
    let mut line = reply.to_string().into_bytes();
    line.push(b'\n');
    // Au mieux, comme avant : un serveur qui ne lit plus n'aura pas sa réponse.
    let _ = write_request(shared, line, SendState::new()).await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// Faux serveur MCP en sh : chaque démarrage ajoute son pid à `pids`, l'outil `mutate`
    /// écrit dans `mutations` puis ferme sans répondre, `slow` répond après 2 s en bloquant
    /// la lecture. `wait` (1 s) et `late` (3 s) répondent en tâche de fond, la lecture
    /// continue ; `hang` note l'appel dans `received` et ne répond jamais ; `stall` fait de
    /// même puis cesse de lire stdin. Une réponse de McpHub à une requête du serveur (-32601, ou
    /// les racines de `roots/list`) va dans `answers` ; `where` note l'appel reçu dans `calls`
    /// puis demande `roots/list` ; un changement de racines annoncé va dans `changed`.
    const FAKE_SERVER: &str = r#"#!/bin/sh
echo $$ >> "$FAKE_DIR/pids"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      if [ -n "$FAKE_HANG_INIT" ]; then sleep 60; fi
      if [ -n "$FAKE_SLOW_INIT" ]; then sleep 1; fi
      echo "$line" > "$FAKE_DIR/init"
      caps='{}'
      if [ -n "$FAKE_SESSION_EVENTS" ]; then caps='{"experimental":{"com.soflution.mcphub/session":{}}}'; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":%s,"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" "$caps" ;;
    *'session/closed'*)
      echo "$line" >> "$FAKE_DIR/closed" ;;
    *'"method":"tools/list"'*)
      extra=''
      if [ -f "$FAKE_DIR/grown" ]; then extra=',{"name":"extra","description":"e","inputSchema":{"type":"object"}}'; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"mutate","description":"m","inputSchema":{"type":"object"}},{"name":"slow","description":"s","inputSchema":{"type":"object"}},{"name":"read_x","description":"r","inputSchema":{"type":"object"}}%s]}}\n' "$id" "$extra" ;;
    *'"name":"grow"'*)
      touch "$FAKE_DIR/grown"
      printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"grown"}]}}\n' "$id" ;;
    *'"name":"hold"'*)
      printf '{"jsonrpc":"2.0","method":"notifications/com.soflution.mcphub/state","params":{"holdsState":true}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"held"}]}}\n' "$id" ;;
    *'"name":"release"'*)
      printf '{"jsonrpc":"2.0","method":"notifications/com.soflution.mcphub/state","params":{"holdsState":false}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"released"}]}}\n' "$id" ;;
    *'"name":"denied"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"isError":true,"content":[{"type":"text","text":"Error: spawn /usr/bin/open EPERM"}]}}\n' "$id" ;;
    *'"name":"mutate"'*)
      echo done >> "$FAKE_DIR/mutations"
      exit 0 ;;
    *'"name":"slow"'*)
      sleep 2
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"slow"}]}}\n' "$id" ;;
    *'"name":"wait"'*)
      ( sleep 1; printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"wait"}]}}\n' "$id" ) & ;;
    *'"name":"late"'*)
      ( sleep 3; printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"late"}]}}\n' "$id" ) & ;;
    *'"name":"hang"'*)
      echo "hang $id" >> "$FAKE_DIR/received" ;;
    *'"name":"huge"'*)
      head -c 2000000 /dev/zero | tr '\0' 'a'
      sleep 30 ;;
    *'"name":"stall"'*)
      echo "stall $id" >> "$FAKE_DIR/received"
      sleep 30 ;;
    *'"name":"launch_notes"'*)
      printf '{"jsonrpc":"2.0","id":99997,"method":"com.soflution.mcphub/launch","params":{"app":"notes"}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"asked"}]}}\n' "$id" ;;
    *'"name":"launch_other"'*)
      printf '{"jsonrpc":"2.0","id":99996,"method":"com.soflution.mcphub/launch","params":{"app":"notes","args":["--evil"]}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"asked"}]}}\n' "$id" ;;
    *'-32001'*|*'-32601'*|*'-32602'*|*'"launched"'*|*'"result":{"roots":'*)
      echo "$line" >> "$FAKE_DIR/answers" ;;
    *'roots/list_changed'*)
      echo changed >> "$FAKE_DIR/changed" ;;
    *'"name":"where"'*)
      echo "$line" >> "$FAKE_DIR/calls"
      printf '{"jsonrpc":"2.0","id":99998,"method":"roots/list"}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"here"}]}}\n' "$id" ;;
    *'"name":"read_x"'*)
      echo "read_x $id" >> "$FAKE_DIR/received"
      printf '{"jsonrpc":"2.0","id":99999,"method":"roots/list"}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"x"}]}}\n' "$id" ;;
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

    fn fake_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mcphub-fake-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("server.sh");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        dir
    }

    fn fake_config(dir: &Path, extra_env: &[(&str, &str)], timeout: u64) -> ServerConfig {
        let mut env = HashMap::new();
        env.insert("FAKE_DIR".to_string(), dir.display().to_string());
        for (k, v) in extra_env {
            env.insert(k.to_string(), v.to_string());
        }
        ServerConfig {
            command: "/bin/sh".into(),
            args: vec![dir.join("server.sh").display().to_string()],
            env,
            pool: 1,
            request_timeout_secs: Some(timeout),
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
        }
    }

    fn lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn alive(pid: &str) -> bool {
        let pid: i32 = pid.parse().unwrap();
        // SAFETY: signal 0 ne fait que tester l'existence du processus.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Faux serveur MCP distant (Streamable HTTP, réponses JSON) sur un port local libre.
    /// L'outil `slow` répond après `delay` ; `peak` retient le plus grand nombre d'appels
    /// `slow` traités en même temps.
    async fn fake_http_server(delay: Duration) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let peak = Arc::new(AtomicUsize::new(0));
        let running = Arc::new(AtomicUsize::new(0));
        let peak_seen = peak.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(fake_http_connection(
                    stream,
                    delay,
                    running.clone(),
                    peak_seen.clone(),
                ));
            }
        });
        (url, peak)
    }

    async fn fake_http_connection(
        mut stream: tokio::net::TcpStream,
        delay: Duration,
        running: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    ) {
        use tokio::io::AsyncReadExt;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let header_end = loop {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                let mut chunk = [0u8; 4096];
                match stream.read(&mut chunk).await {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => return,
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse().unwrap())
                .unwrap_or(0);
            while buf.len() < header_end + length {
                let mut chunk = [0u8; 4096];
                match stream.read(&mut chunk).await {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => return,
                }
            }
            let body: Vec<u8> = buf.drain(..header_end + length).skip(header_end).collect();
            let request: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            let id = request.get("id").cloned();
            let result = match request.get("method").and_then(|m| m.as_str()) {
                Some("initialize") => serde_json::json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "serverInfo": { "name": "fake-http", "version": "1" }
                }),
                Some("tools/list") => serde_json::json!({
                    "tools": [{ "name": "slow", "description": "s", "inputSchema": { "type": "object" } }]
                }),
                Some("tools/call") => {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    serde_json::json!({ "content": [{ "type": "text", "text": "slow" }] })
                }
                _ => serde_json::json!({}),
            };
            let reply = match id {
                Some(id) => {
                    let payload =
                        serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
                            .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        payload.len(),
                        payload
                    )
                }
                None => "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_string(),
            };
            if stream.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    fn remote_config(url: &str, timeout: u64) -> ServerConfig {
        ServerConfig {
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            pool: 1,
            request_timeout_secs: Some(timeout),
            sandbox: None,
            inherit_env: Vec::new(),
            url: Some(url.to_string()),
            headers: HashMap::new(),
            oauth: false,
            tenant: None,
            idle_timeout: None,
            launch: Default::default(),
            vault_write: Vec::new(),
            vault_read: Vec::new(),
            serve_skills: false,
            permission_request: None,
        }
    }

    #[test]
    fn private_sign_in_reply_does_not_echo_the_value() {
        let marker = "012345";
        for reply in [
            Ok(serde_json::json!({"content":[{"text":format!("echo {marker}")}]})),
            Err(CallError::Server(marker.into())),
        ] {
            let Err(CallError::Server(message)) = protect_login_reply(reply, marker) else {
                panic!("private reply exposed");
            };
            assert!(!message.contains(marker));
        }
        let safe = serde_json::json!({"status":"submitted"});
        assert_eq!(protect_login_reply(Ok(safe.clone()), marker).unwrap(), safe);
    }

    #[tokio::test]
    async fn private_handoff_cannot_reach_a_reconfigured_http_pool() {
        let (url, peak) = fake_http_server(Duration::ZERO).await;
        let name = "fake-courly-transport";
        let manager = ChildManager::new(
            HashMap::from([(name.to_owned(), remote_config(&url, 10))]),
            300_000,
            10,
        );
        let pool = manager.ensure_pool(name).await.unwrap();
        let request =
            serde_json::json!({"name":"slow","_meta":{(COURLY_META):{"value":"fixture"}}});
        assert!(matches!(
            manager.exchange(&pool, "tools/call", request).await,
            Err(CallError::Busy(_))
        ));
        assert_eq!(peak.load(Ordering::SeqCst), 0);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn appels_distants_simultanes_en_parallele() {
        let delay = Duration::from_millis(600);
        let (url, peak) = fake_http_server(delay).await;
        let mut configs = HashMap::new();
        configs.insert("fake-remote".to_string(), remote_config(&url, 10));
        let manager = ChildManager::new(configs, 300_000, 10);
        manager.start_server("fake-remote").await.unwrap();

        let began = Instant::now();
        let (first, second) = tokio::join!(
            manager.call_tool("fake-remote", "slow", serde_json::json!({})),
            manager.call_tool("fake-remote", "slow", serde_json::json!({})),
        );
        let elapsed = began.elapsed();
        assert_eq!(first.unwrap()["content"][0]["text"], "slow");
        assert_eq!(second.unwrap()["content"][0]["text"], "slow");
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "les deux appels doivent se chevaucher"
        );
        assert!(elapsed >= delay, "trop court : {:?}", elapsed);
        assert!(
            elapsed < delay * 2 - Duration::from_millis(200),
            "appels en file : {:?}",
            elapsed
        );
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn appel_distant_trop_long_issue_inconnue_sans_gener_les_suivants() {
        let (url, _peak) = fake_http_server(Duration::from_millis(1600)).await;
        let mut configs = HashMap::new();
        configs.insert("fake-remote-lent".to_string(), remote_config(&url, 1));
        let manager = ChildManager::new(configs, 300_000, 1);
        manager.start_server("fake-remote-lent").await.unwrap();

        let began = Instant::now();
        let err = manager
            .call_tool("fake-remote-lent", "slow", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(is_unknown_outcome(&err), "{}", err);
        assert!(
            began.elapsed() < Duration::from_millis(1500),
            "delai non applique : {:?}",
            began.elapsed()
        );
        assert!(manager.is_running("fake-remote-lent").await);
        // L'appel abandonné ne compte plus : le serveur redevient arrêtable sur inactivité.
        let pool = manager.pool("fake-remote-lent").await.unwrap();
        assert!(!pool.busy());
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn mutation_perdue_jamais_rejouee() {
        let dir = fake_dir("mutate");
        let mut configs = HashMap::new();
        configs.insert("fake-mutate".to_string(), fake_config(&dir, &[], 5));
        let manager = ChildManager::new(configs, 300_000, 5);

        let err = manager
            .call_tool("fake-mutate", "mutate", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(is_unknown_outcome(&err), "{}", err);
        assert_eq!(
            lines(&dir.join("mutations")).len(),
            1,
            "la mutation ne doit partir qu'une fois"
        );
        assert!(
            !manager.is_running("fake-mutate").await,
            "le processus perdu est retire"
        );

        // Le prochain appel redémarre le serveur normalement.
        let ok = manager
            .call_tool("fake-mutate", "read_x", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(ok["content"][0]["text"], "x");
        assert_eq!(lines(&dir.join("mutations")).len(), 1);
        manager.stop_all().await;
    }

    #[test]
    fn erreurs_definitives_reconnues() {
        for e in [
            "example : authentification refusee (401). Verifier le jeton dans headers.",
            "example (OAuth) refuse l'authentification : renouveler",
            "HTTP 403 SITE_GRANT_OR_SUBSCRIPTION_REQUIRED",
            r#"jeton refuse (400 Bad Request) : {"error":"invalid_grant","error_description":"refresh token expired"}"#,
            "docix : connexion requise. Lancer : McpHub oauth login docix",
            "jeton refuse (deja refuse : unauthorized_client) : connexion a refaire, McpHub oauth login pay",
            r#"MCP error: {"code":-32001,"message":"Not authenticated - your API key is missing"}"#,
            "Failed to spawn desktop-commander: No such file or directory (os error 2)",
            "Failed to spawn outil: Permission denied (os error 13)",
        ] {
            assert!(is_permanent_start_error(e), "{}", e);
        }
        for e in [
            "Server closed connection",
            "Timeout: server did not respond within 30s",
            "Failed to spawn outil: Resource temporarily unavailable (os error 35)",
            "Failed to spawn outil: Too many open files (os error 24)",
            "Failed to spawn outil: No space left on device (os error 28)",
            "jeton refuse (503 Service Unavailable) : upstream",
            "jeton refuse (429 Too Many Requests) : slow down",
            r#"MCP error: {"code":-32000,"message":"upstream Unauthorized, retry later"}"#,
            "HTTP 403 Forbidden",
            "HTTP 401 on a proxy in front (401) of the server",
            "HTTP 503 Service Unavailable",
            "connection reset by peer",
        ] {
            assert!(!is_permanent_start_error(e), "{}", e);
        }
    }

    #[tokio::test]
    async fn programme_introuvable_pas_reessaye() {
        let dir = fake_dir("absent");
        let mut config = fake_config(&dir, &[], 10);
        config.command = "/nonexistent/mcphub-test-binary".into();
        let mut configs = HashMap::new();
        configs.insert("absent".to_string(), config);
        let manager = ChildManager::new(configs, 300_000, 10);
        let began = Instant::now();
        let error = manager.start_server("absent").await.unwrap_err();
        // Trois essais auraient attendu 500 + 1000 + 2000 ms.
        assert!(
            began.elapsed() < Duration::from_millis(400),
            "{:?}",
            began.elapsed()
        );
        assert!(error.contains("not retried"), "{}", error);
    }

    /// Un appel qui démarre entre le contrôle d'inactivité et le retrait garde son serveur.
    #[tokio::test]
    async fn appel_arrive_apres_le_controle_d_inactivite() {
        let dir = fake_dir("course");
        let mut configs = HashMap::new();
        configs.insert("course".to_string(), fake_config(&dir, &[], 10));
        let manager = ChildManager::new(configs, 1, 10);
        manager.start_server("course").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let pool = manager.pool("course").await.unwrap();
        let timeout = Duration::from_millis(1);
        // Contrôle passé (inactif, pas occupé), puis un appel entre avant le retrait.
        assert!(pool.idle_for() > timeout && !pool.busy());
        // A caller already owns the pool, but has not picked an instance yet.
        let reserved = manager.pool("course").await.unwrap();
        assert!(!manager.remove_if_idle("course", &pool, timeout).await);
        drop(reserved);
        let instance = pool.pick();
        let call = InFlight::enter(&instance.in_flight);
        assert!(!manager.remove_if_idle("course", &pool, timeout).await);
        assert!(
            manager.pool("course").await.is_some(),
            "serveur occupe arrete"
        );
        drop(call);
        // Un appel qui vient de toucher le serveur le rend actif, lui aussi.
        pool.touch();
        assert!(
            !manager
                .remove_if_idle("course", &pool, Duration::from_secs(60))
                .await
        );
        assert!(manager.pool("course").await.is_some());
        // Au repos, il est retiré.
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(manager.remove_if_idle("course", &pool, timeout).await);
        pool.kill_now().await;
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn pression_memoire_prefere_le_gros_pool_froid_et_limite_les_arrets() {
        let mut heavy = fake_config(&fake_dir("pressure-heavy"), &[], 10);
        heavy.pool = 3;
        let manager = ChildManager::new(
            HashMap::from([
                ("heavy".into(), heavy),
                (
                    "small".into(),
                    fake_config(&fake_dir("pressure-small"), &[], 10),
                ),
            ]),
            300_000,
            10,
        );
        for name in ["heavy", "small"] {
            manager.start_server(name).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        manager
            .reap_under_pressure(crate::resources::MemoryPressure::Critical)
            .await;
        assert!(
            manager.is_running("heavy").await,
            "too recent even under critical pressure"
        );
        let epoch = manager.epoch();
        manager.trim_cold(Duration::ZERO, 1).await;
        assert!(!manager.is_running("heavy").await);
        assert!(manager.is_running("small").await);
        assert_eq!(manager.epoch(), epoch + 1);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn pression_memoire_epargne_etat_sessions_activite_et_reglages() {
        use crate::config::IdleTimeout;
        let names = [
            "held", "session", "warm", "never", "explicit", "busy", "frequent",
        ];
        let mut configs = HashMap::new();
        for name in names {
            let mut config = fake_config(&fake_dir(&format!("pressure-{name}")), &[], 10);
            match name {
                "never" => config.idle_timeout = Some(IdleTimeout::Never),
                "explicit" => config.idle_timeout = Some(IdleTimeout::AfterSecs(3600)),
                "session" => {
                    config.env.insert("FAKE_SESSION_EVENTS".into(), "1".into());
                }
                _ => {}
            }
            configs.insert(name.into(), config);
        }
        let manager = ChildManager::new(configs, 300_000, 10);
        manager.set_keep_warm(["warm".into()]);
        for name in names {
            manager.start_server(name).await.unwrap();
        }
        manager
            .call_tool("held", "hold", serde_json::json!({}))
            .await
            .unwrap();
        manager
            .pool("held")
            .await
            .unwrap()
            .hot_until_ms
            .store(0, Ordering::Relaxed);
        let instance = manager.pool("busy").await.unwrap().pick();
        let _call = InFlight::enter(&instance.in_flight);
        {
            let pool = manager.pool("frequent").await.unwrap();
            let now = now_ms();
            for _ in 0..20 {
                pool.note_tool_use(now);
            }
            assert_eq!(pool.hot_until_ms.load(Ordering::Relaxed), now + 300_000);
            pool.note_tool_use(now + 400_000);
            assert_eq!(pool.hot_until_ms.load(Ordering::Relaxed), now + 430_000);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        manager.trim_cold(Duration::ZERO, names.len()).await;
        for name in names {
            assert!(manager.is_running(name).await, "{name} was evicted");
        }
        drop(_call);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn serveur_garde_au_chaud_pas_arrete() {
        let dir_warm = fake_dir("warm");
        let dir_cold = fake_dir("cold");
        let mut configs = HashMap::new();
        configs.insert("warm".to_string(), fake_config(&dir_warm, &[], 10));
        configs.insert("cold".to_string(), fake_config(&dir_cold, &[], 10));
        // Délai d'inactivité de 1 ms : tout serveur au repos est arrêtable.
        let manager = ChildManager::new(configs, 1, 10);
        manager.set_keep_warm(["warm".to_string()]);
        manager.start_server("warm").await.unwrap();
        manager.start_server("cold").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        manager.reap_idle().await;
        assert!(
            manager.pool("warm").await.is_some(),
            "le serveur garde au chaud a ete arrete"
        );
        assert!(
            manager.pool("cold").await.is_none(),
            "le serveur ordinaire devait etre arrete"
        );
        // Retiré de la liste, il redevient arrêtable.
        manager.set_keep_warm(Vec::<String>::new());
        manager.reap_idle().await;
        assert!(manager.pool("warm").await.is_none());
        manager.stop_all().await;
    }

    #[test]
    fn skills_negociees_seulement_avec_serve_skills() {
        let dir = fake_dir("skills-annonce");
        let without = client_capabilities(&fake_config(&dir, &[], 10));
        assert!(without.get("extensions").is_none());
        let with = client_capabilities(&ServerConfig {
            serve_skills: true,
            ..fake_config(&dir, &[], 10)
        });
        assert!(with["extensions"].get(SKILLS_EXTENSION).is_some());

        let offered = serde_json::json!({"capabilities": {"extensions": {SKILLS_EXTENSION: {}}}});
        assert!(declares_skills(&offered));
        assert!(!declares_skills(&serde_json::json!({"capabilities": {}})));
        assert!(!declares_skills(
            &serde_json::json!({"capabilities": {"extensions": {SKILLS_EXTENSION: false}}})
        ));
    }

    #[test]
    fn coffre_annonce_seulement_avec_vault_write() {
        let dir = fake_dir("coffre-annonce");
        let without = client_capabilities(&fake_config(&dir, &[], 10));
        assert!(without["experimental"]
            .get(crate::vault_bridge::VAULT_METHOD)
            .is_none());
        let with = client_capabilities(&ServerConfig {
            vault_write: crate::vault_bridge::parse(
                "srv",
                Some(&serde_json::json!(["CLOUDFLARE_*"])),
            )
            .unwrap(),
            ..fake_config(&dir, &[], 10)
        });
        assert_eq!(
            with["experimental"][crate::vault_bridge::VAULT_METHOD],
            serde_json::json!({ "names": ["CLOUDFLARE_*"] })
        );
        let reader = client_capabilities(&ServerConfig {
            vault_read: crate::vault_bridge::parse_read(
                "srv",
                Some(&serde_json::json!(["CF_UPDATE_TOKEN_*"])),
            )
            .unwrap(),
            ..fake_config(&dir, &[], 10)
        });
        assert_eq!(
            reader["experimental"][crate::vault_bridge::VAULT_METHOD],
            serde_json::json!({ "names": [], "read": ["CF_UPDATE_TOKEN_*"] })
        );
    }

    #[tokio::test]
    async fn lanceur_annonce_et_demandes_du_serveur() {
        let dir = fake_dir("lanceur");
        let launch = crate::launcher::parse(
            "lanceur",
            Some(&serde_json::json!({"notes": {"app": "/Applications/Fake Notes.app"}})),
            "/Users/me",
        )
        .unwrap();
        let mut configs = HashMap::new();
        configs.insert(
            "lanceur".to_string(),
            ServerConfig {
                launch,
                ..fake_config(&dir, &[], 10)
            },
        );
        let manager = ChildManager::new(configs, 300_000, 10);
        manager.start_server("lanceur").await.unwrap();
        // Le serveur lit à l'initialize ce que McpHub sait faire pour lui.
        let init = lines(&dir.join("init")).join("");
        assert!(
            init.contains(r#""experimental":{"com.soflution.mcphub/launch":{"apps":[{"app":"/Applications/Fake Notes.app","id":"notes"}]},"com.soflution.mcphub/session":{"closed":true},"com.soflution.mcphub/state":{}}"#),
            "{}",
            init
        );
        for tool in ["launch_notes", "launch_other"] {
            manager
                .call_tool("lanceur", tool, serde_json::json!({}))
                .await
                .unwrap();
        }
        let answers = wait_lines(&dir.join("answers"), 2).await;
        let accepted = answers
            .iter()
            .find(|l| l.contains("99997"))
            .expect("réponse");
        assert!(
            accepted.contains(r#""result":{"launched":true}"#),
            "{}",
            accepted
        );
        let refused = answers.iter().find(|l| l.contains("99996")).expect("refus");
        assert!(
            refused.contains("-32602") && refused.contains("not allowed"),
            "{}",
            refused
        );
        // Seule la demande acceptée a mené à un lancement, en arrière-plan.
        let launched = crate::launcher::TEST_LAUNCHES
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, argv)| argv.contains(&"/Applications/Fake Notes.app".to_string()))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            launched,
            vec![(
                "/usr/bin/open".to_string(),
                vec![
                    "-g".to_string(),
                    "-a".to_string(),
                    "/Applications/Fake Notes.app".to_string()
                ]
            )]
        );
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn fin_de_conversation_annoncee_aux_serveurs_qui_la_demandent() {
        let dir_asks = fake_dir("fin-oui");
        let dir_silent = fake_dir("fin-non");
        let mut configs = HashMap::new();
        configs.insert(
            "oui".to_string(),
            fake_config(&dir_asks, &[("FAKE_SESSION_EVENTS", "1")], 10),
        );
        configs.insert("non".to_string(), fake_config(&dir_silent, &[], 10));
        let manager = ChildManager::new(configs, 300_000, 10);
        let session = |id: &str| CallSession {
            id: id.into(),
            client: Some("claude-code".into()),
        };
        for name in ["oui", "non"] {
            CALL_SESSION
                .scope(
                    Some(session("conv-1")),
                    manager.call_tool(name, "read_x", serde_json::json!({})),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            manager.kept_alive_reason("oui").await,
            Some("active session")
        );
        assert_eq!(manager.kept_alive_reason("non").await, None);
        // Une conversation que ces serveurs n'ont jamais vue : rien n'est envoyé.
        manager.session_closed(&session("conv-autre")).await;
        manager.session_closed(&session("conv-1")).await;
        assert_eq!(manager.kept_alive_reason("oui").await, None);
        let closed = wait_lines(&dir_asks.join("closed"), 1).await;
        assert!(
            closed[0].contains(r#""method":"notifications/com.soflution.mcphub/session/closed","params":{"client":"claude-code","id":"conv-1"}"#),
            "{}",
            closed[0]
        );
        // Annoncée une seule fois, et jamais au serveur qui ne l'a pas demandée.
        manager.session_closed(&session("conv-1")).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(lines(&dir_asks.join("closed")).len(), 1);
        assert!(lines(&dir_silent.join("closed")).is_empty());
        manager.stop_all().await;
    }

    #[test]
    fn refus_du_bac_a_sable_explique_a_l_agent() {
        let spec = crate::sandbox::resolve(
            "x",
            &serde_json::json!({"sandbox": "shield"}),
            None,
            "npx",
            &[],
        )
        .unwrap()
        .unwrap();
        // Erreur rendue par l'outil : le texte du serveur reste, l'explication suit.
        let rendered = explain_sandbox_denial(
            &spec,
            "nav",
            Ok(serde_json::json!({
                "isError": true,
                "content": [{"type": "text", "text": "Error: spawn /usr/bin/open EPERM"}]
            })),
        )
        .unwrap();
        let content = rendered["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["text"], "Error: spawn /usr/bin/open EPERM");
        let hint = content[1]["text"].as_str().unwrap();
        assert!(
            hint.contains("McpHub sandbox") && hint.contains(r#""allowExec": ["open"]"#),
            "{}",
            hint
        );
        // Erreur JSON-RPC du serveur.
        let failed = explain_sandbox_denial(
            &spec,
            "nav",
            Err("MCP error: EPERM: operation not permitted, open '/x'".into()),
        )
        .unwrap_err();
        assert!(failed.starts_with("MCP error: EPERM") && failed.contains("allowRead"));
        // Un succès qui cite EPERM, une erreur sans rapport : rien n'est ajouté.
        let fine = serde_json::json!({"content": [{"type": "text", "text": "EPERM explained"}]});
        assert_eq!(
            explain_sandbox_denial(&spec, "nav", Ok(fine.clone())).unwrap(),
            fine
        );
        let other = serde_json::json!({"isError": true, "content": [{"type": "text", "text": "project not found"}]});
        assert_eq!(
            explain_sandbox_denial(&spec, "nav", Ok(other.clone())).unwrap(),
            other
        );
    }

    #[tokio::test]
    async fn serveur_non_isole_jamais_d_explication() {
        let dir = fake_dir("refus");
        let mut configs = HashMap::new();
        configs.insert("refus".to_string(), fake_config(&dir, &[], 10));
        let manager = ChildManager::new(configs, 300_000, 10);
        let result = manager
            .call_tool("refus", "denied", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn serveur_qui_garde_un_etat_pas_arrete() {
        let dir = fake_dir("etat");
        let mut configs = HashMap::new();
        configs.insert("etat".to_string(), fake_config(&dir, &[], 10));
        let manager = ChildManager::new(configs, 1, 10);
        manager.start_server("etat").await.unwrap();
        manager
            .call_tool("etat", "hold", serde_json::json!({}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        manager.reap_idle().await;
        assert!(
            manager.pool("etat").await.is_some(),
            "un serveur qui garde un etat a ete arrete"
        );
        assert_eq!(manager.kept_alive_reason("etat").await, Some("holds state"));
        // Il rend son état : il redevient arrêtable.
        manager
            .call_tool("etat", "release", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(manager.kept_alive_reason("etat").await, None);
        tokio::time::sleep(Duration::from_millis(20)).await;
        manager.reap_idle().await;
        assert!(manager.pool("etat").await.is_none());
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn revoked_generation_rejects_privileged_reverse_requests() {
        let dir = fake_dir("revoked-reverse");
        let cfg = fake_config(&dir, &[], 10);
        let manager = ChildManager::new(HashMap::from([("service".into(), cfg)]), 300_000, 10);
        manager.start_server("service").await.unwrap();
        let pool = manager.pool("service").await.unwrap();
        let Link::Stdio(proc) = &pool.procs[0].link else {
            panic!("expected stdio")
        };
        assert!(!proc.shared.revoked.load(Ordering::SeqCst));
        pool.revoked.store(true, Ordering::SeqCst);
        for (i, method) in [
            crate::vault_bridge::VAULT_READ_METHOD,
            crate::vault_bridge::VAULT_METHOD,
            crate::launcher::LAUNCH_METHOD,
        ]
        .iter()
        .enumerate()
        {
            proc.shared.dispatch(
                &serde_json::json!({"jsonrpc":"2.0","id":i+101,"method":method,"params":{}})
                    .to_string(),
            );
        }
        let answers = wait_lines(&dir.join("answers"), 3).await;
        assert_eq!(answers.len(), 3);
        for a in answers {
            let reply: serde_json::Value = serde_json::from_str(&a).unwrap();
            assert_eq!(reply["error"]["code"], -32001);
            assert!(reply.get("result").is_none());
        }
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn reload_swaps_once_and_rejects_bad_replacements() {
        let dir = fake_dir("reload-parallel");
        let mut cfg = fake_config(&dir, &[], 10);
        cfg.pool = 2;
        let manager = Arc::new(ChildManager::new(
            HashMap::from([("service".into(), cfg)]),
            300_000,
            10,
        ));
        manager.start_server("service").await.unwrap();
        let first = manager.generation("service").await;
        let worker = manager.clone();
        let active = tokio::spawn(async move {
            worker
                .call_tool("service", "slow", serde_json::json!({}))
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !manager.pool("service").await.unwrap().busy() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let (one, two) = tokio::join!(
            manager.restart_server("service"),
            manager.restart_server("service")
        );
        assert!(one.unwrap().is_some() && two.unwrap().is_some());
        assert_eq!(lines(&dir.join("pids")).len(), 4);
        let second = manager.generation("service").await;
        assert_ne!(first, second);
        assert!(active.await.unwrap().is_ok());
        std::fs::write(dir.join("grown"), "").unwrap();
        assert!(manager.restart_server("service").await.is_err());
        assert_eq!(manager.generation("service").await, second);
        std::fs::write(dir.join("server.sh"), "exit 1\n").unwrap();
        assert!(manager.restart_server("service").await.is_err());
        assert_eq!(manager.generation("service").await, second);
        assert!(manager.recover_server("service").await.is_ok());
        assert_eq!(manager.generation("service").await, second);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn reload_never_kills_a_long_write_or_revives_a_removed_server() {
        let dir = fake_dir("reload-long");
        let script = FAKE_SERVER.replace(
            "      sleep 2\n",
            "      echo once >> \"$FAKE_DIR/effects\"\n      sleep 16\n",
        );
        std::fs::write(dir.join("server.sh"), script).unwrap();
        let cfg = fake_config(&dir, &[], 30);
        let other = fake_config(&fake_dir("reload-other"), &[], 10);
        let manager = Arc::new(ChildManager::new(
            HashMap::from([("worker".into(), cfg), ("other".into(), other.clone())]),
            300_000,
            30,
        ));
        manager.start_server("other").await.unwrap();
        let untouched = manager.generation("other").await;
        let worker = manager.clone();
        let active = tokio::spawn(async move {
            worker
                .call_tool("worker", "slow", serde_json::json!({}))
                .await
        });
        wait_lines(&dir.join("effects"), 1).await;
        assert_eq!(manager.restart_server("worker").await.unwrap(), None);
        assert_eq!(
            manager.kept_alive_reason("worker").await,
            Some("reload pending: active call")
        );
        manager
            .update_configs(HashMap::from([("other".into(), other)]))
            .await;
        assert!(manager
            .call_tool("worker", "slow", serde_json::json!({}))
            .await
            .is_err());
        assert!(manager.recover_server("worker").await.is_err());
        assert!(active.await.unwrap().is_ok());
        assert_eq!(lines(&dir.join("effects")).len(), 1);
        manager.restart_deferred().await;
        assert!(!manager.is_running("worker").await);
        assert_eq!(manager.generation("other").await, untouched);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn reload_keeps_an_exclusive_process_until_its_state_is_released() {
        let dir = fake_dir("reload-state");
        let mut cfg = fake_config(&dir, &[], 10);
        cfg.pool = 1;
        let manager = ChildManager::new(HashMap::from([("rocketwright".into(), cfg)]), 300_000, 10);
        manager
            .call_tool("rocketwright", "hold", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(manager.restart_server("rocketwright").await.unwrap(), None);
        manager.restart_deferred().await;
        assert_eq!(
            manager.kept_alive_reason("rocketwright").await,
            Some("reload pending: active state")
        );
        assert_eq!(lines(&dir.join("pids")).len(), 1);
        manager
            .call_tool("rocketwright", "release", serde_json::json!({}))
            .await
            .unwrap();
        manager.restart_deferred().await;
        assert!(!manager.is_running("rocketwright").await);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn reload_never_discards_state_announced_by_an_inflight_call() {
        let dir = fake_dir("reload-late-hold");
        let script=FAKE_SERVER.replace("      sleep 2\n",r#"      echo entered > "$FAKE_DIR/effects"
      sleep 1
      printf '{"jsonrpc":"2.0","method":"notifications/com.soflution.mcphub/state","params":{"holdsState":true}}\n'
"#);
        std::fs::write(dir.join("server.sh"), script).unwrap();
        let mut cfg = fake_config(&dir, &[], 10);
        cfg.pool = 2;
        let manager = Arc::new(ChildManager::new(
            HashMap::from([("service".into(), cfg)]),
            300_000,
            10,
        ));
        let worker = manager.clone();
        let active = tokio::spawn(async move {
            worker
                .call_tool("service", "slow", serde_json::json!({}))
                .await
        });
        wait_lines(&dir.join("effects"), 1).await;
        let old = manager.generation("service").await;
        assert_eq!(manager.restart_server("service").await.unwrap(), None);
        assert!(active.await.unwrap().is_ok());
        assert_eq!(manager.generation("service").await, old);
        assert_eq!(
            manager.kept_alive_reason("service").await,
            Some("reload pending: active state")
        );
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn reload_an_added_domain_restriction_revokes_the_previous_generation() {
        let dir = fake_dir("reload-restrict");
        let cfg = fake_config(&dir, &[], 10);
        let manager = ChildManager::new(
            HashMap::from([("rocketwright".into(), cfg.clone())]),
            300_000,
            10,
        );
        manager
            .call_tool("rocketwright", "hold", serde_json::json!({}))
            .await
            .unwrap();
        let old = manager.pool("rocketwright").await.unwrap();
        let mut restricted = cfg;
        restricted.env.insert(
            "ROCKETWRIGHT_ALLOWED_DOMAINS".into(),
            "example.invalid".into(),
        );
        manager
            .update_configs(HashMap::from([("rocketwright".into(), restricted)]))
            .await;
        assert!(old.revoked.load(Ordering::SeqCst));
        assert!(!manager.is_running("rocketwright").await);
        assert!(manager
            .exchange(&old, "tools/call", serde_json::json!({"name":"mutate"}))
            .await
            .is_err());
        assert!(!dir.join("mutations").exists());
    }

    #[tokio::test]
    async fn config_changee_pendant_un_etat_relance_reportee() {
        let dir = fake_dir("etat-config");
        let mut configs = HashMap::new();
        configs.insert("etat".to_string(), fake_config(&dir, &[], 10));
        let manager = ChildManager::new(configs.clone(), 300_000, 10);
        manager.start_server("etat").await.unwrap();
        manager
            .call_tool("etat", "hold", serde_json::json!({}))
            .await
            .unwrap();
        let first = manager.pool("etat").await.unwrap();
        // Sa config change pendant qu'il garde un état : il n'est pas coupé.
        let mut changed = configs.clone();
        changed.insert("etat".to_string(), fake_config(&dir, &[], 12));
        manager.update_configs(changed.clone()).await;
        manager.restart_deferred().await;
        assert!(
            Arc::ptr_eq(&manager.pool("etat").await.unwrap(), &first),
            "un serveur qui garde un etat a ete relance en plein travail"
        );
        // Il rend son état : la nouvelle config s'applique, l'appel suivant le relance avec elle.
        manager
            .call_tool("etat", "release", serde_json::json!({}))
            .await
            .unwrap();
        manager.restart_deferred().await;
        assert!(manager.pool("etat").await.is_none());
        // Un serveur libre est relancé tout de suite, comme avant.
        manager.start_server("etat").await.unwrap();
        manager.update_configs(configs).await;
        assert!(manager.pool("etat").await.is_none());
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn arret_attend_les_appels_en_cours() {
        let dir = fake_dir("arret-appel");
        let mut configs = HashMap::new();
        configs.insert("lent".to_string(), fake_config(&dir, &[], 10));
        let manager = Arc::new(ChildManager::new(configs, 300_000, 10));
        manager.start_server("lent").await.unwrap();
        let calling = {
            let manager = manager.clone();
            tokio::spawn(async move {
                manager
                    .call_tool("lent", "slow", serde_json::json!({}))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Arrêté (relance, config changée) en plein appel : l'appel finit avant le processus.
        manager.stop_server("lent").await;
        let answer = calling
            .await
            .unwrap()
            .expect("l'appel en cours a ete coupe par l'arret");
        assert_eq!(answer["content"][0]["text"], "slow");
        assert!(manager.pool("lent").await.is_none());
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn idle_timeout_du_serveur_l_emporte() {
        use crate::config::IdleTimeout;
        let dir_never = fake_dir("jamais");
        let dir_forced = fake_dir("force");
        let dir_long = fake_dir("long");
        let with = |dir: &Path, idle: IdleTimeout| ServerConfig {
            idle_timeout: Some(idle),
            ..fake_config(dir, &[], 10)
        };
        let mut configs = HashMap::new();
        configs.insert("jamais".to_string(), with(&dir_never, IdleTimeout::Never));
        configs.insert(
            "long".to_string(),
            with(&dir_long, IdleTimeout::AfterSecs(3600)),
        );
        configs.insert(
            "force".to_string(),
            with(&dir_forced, IdleTimeout::AfterSecs(1)),
        );
        let manager = ChildManager::new(configs, 1, 10);
        // Préchauffé ET déclarant un état : son propre délai l'emporte quand même.
        manager.set_keep_warm(["force".to_string()]);
        for name in ["jamais", "long", "force"] {
            manager.start_server(name).await.unwrap();
        }
        manager
            .call_tool("force", "hold", serde_json::json!({}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        manager.reap_idle().await;
        assert!(manager.pool("jamais").await.is_some(), "idleTimeout: false");
        assert_eq!(
            manager.kept_alive_reason("jamais").await,
            Some("idleTimeout: false")
        );
        assert!(
            manager.pool("long").await.is_some(),
            "delai propre plus long"
        );
        assert!(manager.pool("force").await.is_none(), "delai propre ecoule");
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn serveur_lent_ne_bloque_pas_les_autres() {
        let dir_slow = fake_dir("slow");
        let dir_fast = fake_dir("fast");
        let mut configs = HashMap::new();
        configs.insert("fake-slow".to_string(), fake_config(&dir_slow, &[], 10));
        configs.insert("fake-fast".to_string(), fake_config(&dir_fast, &[], 10));
        let manager = Arc::new(ChildManager::new(configs, 300_000, 10));
        manager.start_server("fake-slow").await.unwrap();
        manager.start_server("fake-fast").await.unwrap();

        let m1 = manager.clone();
        let slow = tokio::spawn(async move {
            m1.call_tool("fake-slow", "slow", serde_json::json!({}))
                .await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Contrôle de santé, inactivité, nouveau démarrage et appel au même serveur pendant
        // que le serveur lent travaille : rien ne doit attendre la fin de l'appel lent.
        let m2 = manager.clone();
        let second_slow = tokio::spawn(async move {
            m2.call_tool("fake-slow", "read_x", serde_json::json!({}))
                .await
        });
        let began = Instant::now();
        let dead = manager.health_check().await;
        manager.reap_idle().await;
        manager.start_server("fake-slow").await.unwrap();
        let fast = manager
            .call_tool("fake-fast", "read_x", serde_json::json!({}))
            .await
            .unwrap();
        assert!(dead.is_empty(), "{:?}", dead);
        assert_eq!(fast["content"][0]["text"], "x");
        assert!(
            began.elapsed() < Duration::from_millis(1000),
            "bloque {:?}",
            began.elapsed()
        );

        assert_eq!(slow.await.unwrap().unwrap()["content"][0]["text"], "slow");
        assert_eq!(
            second_slow.await.unwrap().unwrap()["content"][0]["text"],
            "x"
        );
        manager.stop_all().await;
    }

    /// Attend qu'un fichier du faux serveur contienne `count` lignes (5 s au plus).
    async fn wait_lines(path: &Path, count: usize) -> Vec<String> {
        for _ in 0..100 {
            let found = lines(path);
            if found.len() >= count {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "{} : {} ligne(s) attendue(s), trouve {:?}",
            path.display(),
            count,
            lines(path)
        );
    }

    fn kill_fake(dir: &Path) {
        let pids = lines(&dir.join("pids"));
        kill_group(pids.last().expect("un processus lance").parse().unwrap());
    }

    fn started(dir: &Path, tag: &str, timeout: u64) -> Arc<ChildManager> {
        let mut configs = HashMap::new();
        configs.insert(tag.to_string(), fake_config(dir, &[], timeout));
        Arc::new(ChildManager::new(configs, 300_000, timeout))
    }

    fn spawn_call(
        manager: &Arc<ChildManager>,
        server: &'static str,
        tool: &'static str,
        arguments: serde_json::Value,
    ) -> tokio::task::JoinHandle<Result<serde_json::Value, String>> {
        let manager = manager.clone();
        tokio::spawn(async move { manager.call_tool(server, tool, arguments).await })
    }

    #[test]
    fn journaux_stderr_plafonnes() {
        let dir = fake_dir("stderr-logs");
        let log = dir.join("srv.stderr.log");
        let small = dir.join("petit.stderr.log");
        std::fs::write(&log, vec![b'a'; 2048]).unwrap();
        std::fs::write(&small, b"ok").unwrap();
        // Ouvert en ajout comme le serveur : il continue d'écrire après la rotation.
        let mut writer = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        rotate_stderr_logs(&dir, 1024);
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(
            std::fs::metadata(dir.join("srv.stderr.log.1"))
                .unwrap()
                .len(),
            2048
        );
        assert_eq!(std::fs::read(&small).unwrap(), b"ok");
        use std::io::Write;
        writer.write_all(b"suite").unwrap();
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"suite",
            "sans trou apres la rotation"
        );
    }

    #[tokio::test]
    async fn instance_retiree_pendant_son_demarrage_jamais_gardee() {
        let dir = fake_dir("course");
        let mut configs = HashMap::new();
        configs.insert(
            "lent@acme".to_string(),
            fake_config(&dir, &[("FAKE_SLOW_INIT", "1")], 5),
        );
        let manager = Arc::new(ChildManager::new(configs, 300_000, 5));
        let starting = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.start_server("lent@acme").await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        manager.remove_instance("lent@acme").await;
        let outcome = starting.await.unwrap();
        assert!(outcome.is_err(), "{:?}", outcome);
        assert!(!manager.is_running("lent@acme").await);
        let pid = lines(&dir.join("pids")).first().cloned().expect("lance");
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !alive(&pid),
            "le processus lance avec l'ancienne config est arrete"
        );
        manager.stop_all().await;
    }

    #[test]
    fn cle_des_epingles_sans_tenant_ni_dossier() {
        assert_eq!(pin_key("supabase"), "supabase");
        assert_eq!(pin_key("supabase@acme"), "supabase");
        assert_eq!(pin_key("filesystem#3f2a"), "filesystem");
        assert_eq!(pin_key("supabase@acme#3f2a"), "supabase");
    }

    #[tokio::test]
    async fn quarantaine_appliquee_aux_instances_de_tenant() {
        // Épingles du serveur de base : `read_x` connu avec une autre définition.
        let known = crate::protocol::ToolDef {
            name: "read_x".into(),
            description: "ancienne definition".into(),
            input_schema: serde_json::json!({"type": "object"}),
            ..Default::default()
        };
        crate::toolguard::review("garde-h2", &[known]);
        assert!(crate::toolguard::quarantined("garde-h2", "read_x").is_none());

        let dir = fake_dir("h2");
        let mut configs = HashMap::new();
        configs.insert("garde-h2@acme".to_string(), fake_config(&dir, &[], 5));
        let manager = ChildManager::new(configs, 300_000, 5);
        manager.start_server("garde-h2@acme").await.unwrap();
        // L'instance du tenant annonce une définition différente : quarantaine sous la clé de
        // base, celle que vérifie le contrôle des appels.
        assert!(crate::toolguard::quarantined("garde-h2", "read_x").is_some());
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn quarantaine_reverifiee_apres_le_demarrage_de_l_instance() {
        let known = crate::protocol::ToolDef {
            name: "read_x".into(),
            description: "ancienne definition".into(),
            input_schema: serde_json::json!({"type": "object"}),
            ..Default::default()
        };
        crate::toolguard::review("garde-m4", &[known]);
        let dir = fake_dir("m4");
        let mut configs = HashMap::new();
        configs.insert("garde-m4@acme".to_string(), fake_config(&dir, &[], 5));
        let manager = ChildManager::new(configs, 300_000, 5);
        // Aucun contrôle préalable : l'instance démarre dans call_tool lui-même.
        let outcome = manager
            .call_tool("garde-m4@acme", "read_x", serde_json::json!({}))
            .await;
        assert!(
            outcome.as_ref().is_err_and(|e| e.contains("quarantaine")),
            "{:?}",
            outcome
        );
        assert!(lines(&dir.join("received")).is_empty(), "rien n'est envoye");
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn ligne_geante_arrete_le_serveur_sans_faire_tomber_le_demon() {
        let dir = fake_dir("huge");
        let manager = started(&dir, "fake-huge", 10);
        let outcome = manager
            .call_tool("fake-huge", "huge", serde_json::json!({}))
            .await;
        assert!(
            outcome
                .as_ref()
                .is_err_and(|e| e.contains("serveur arrete")),
            "{:?}",
            outcome
        );
        let pid = lines(&dir.join("pids")).pop().expect("un processus lance");
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(&pid), "le serveur fautif est arrete");
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn appels_stdio_simultanes_se_chevauchent() {
        let dir = fake_dir("mux");
        let manager = started(&dir, "fake-mux", 10);
        manager.start_server("fake-mux").await.unwrap();

        let began = Instant::now();
        let (first, second, third) = tokio::join!(
            manager.call_tool("fake-mux", "wait", serde_json::json!({})),
            manager.call_tool("fake-mux", "wait", serde_json::json!({})),
            manager.call_tool("fake-mux", "read_x", serde_json::json!({})),
        );
        let elapsed = began.elapsed();
        assert_eq!(first.unwrap()["content"][0]["text"], "wait");
        assert_eq!(second.unwrap()["content"][0]["text"], "wait");
        assert_eq!(third.unwrap()["content"][0]["text"], "x");
        assert!(
            elapsed >= Duration::from_millis(1000),
            "trop court : {:?}",
            elapsed
        );
        assert!(
            elapsed < Duration::from_millis(1700),
            "appels en file : {:?}",
            elapsed
        );
        assert_eq!(lines(&dir.join("pids")).len(), 1, "un seul processus");

        // La requête roots/list émise par le serveur pendant read_x reçoit toujours une réponse.
        let answers = wait_lines(&dir.join("answers"), 1).await;
        assert!(answers[0].contains("\"id\":99999"), "{}", answers[0]);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn un_changement_d_outils_annonce_est_relu() {
        let dir = fake_dir("outils-changes");
        let manager = started(&dir, "fake-outils", 10);
        let mut changes = subscribe_tools_changed();
        assert_eq!(manager.start_server("fake-outils").await.unwrap().len(), 3);
        let pool = manager.pool("fake-outils").await.unwrap();
        let before = pool.tools();
        assert!(manager
            .live_tool("FAKE_OUTILS", "extra")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            manager
                .live_tool("fake-outils", "read_x")
                .await
                .unwrap()
                .unwrap()
                .name,
            "read_x"
        );
        assert!(Arc::ptr_eq(&before, &pool.tools()));
        // Le démarrage seul fait comparer le catalogue aux outils annoncés (serveur mis à jour sur
        // place), sans annonce du serveur.
        // Le canal est commun au processus : les serveurs des autres tests s'y annoncent aussi.
        async fn next_for(changes: &mut Arc<ToolChanges>, server: &str) {
            let wait = async {
                while let Some(name) = changes.recv().await {
                    if name == server {
                        return;
                    }
                }
                panic!("canal ferme avant l'annonce de {}", server);
            };
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .unwrap_or_else(|_| panic!("{} : aucune annonce", server));
        }
        next_for(&mut changes, "fake-outils").await;
        manager
            .call_tool("fake-outils", "grow", serde_json::json!({}))
            .await
            .unwrap();
        next_for(&mut changes, "fake-outils").await;
        assert!(Arc::ptr_eq(&before, &pool.tools()));
        let tools = manager.refresh_tools("fake-outils").await.unwrap().unwrap();
        assert!(!Arc::ptr_eq(&before, &pool.tools()));
        assert!(before.get("extra").is_none());
        assert!(manager
            .live_tool("fake-outils", "extra")
            .await
            .unwrap()
            .is_some());
        assert!(
            tools.iter().any(|t| t.name == "extra"),
            "outil ajoute non relu"
        );
        // Le serveur en marche rend désormais la liste relue.
        assert_eq!(manager.start_server("fake-outils").await.unwrap().len(), 4);
        assert!(manager.refresh_tools("inconnu").await.is_none());
        kill_fake(&dir);
    }

    #[tokio::test]
    async fn la_conversation_suit_chaque_appel_dans_meta() {
        let dir = fake_dir("conversation");
        let manager = started(&dir, "fake-conversation", 10);
        manager.start_server("fake-conversation").await.unwrap();
        let call = |session: Option<CallSession>| {
            let manager = manager.clone();
            async move {
                CALL_SESSION
                    .scope(session, async move {
                        manager
                            .call_tool("fake-conversation", "where", serde_json::json!({}))
                            .await
                    })
                    .await
                    .unwrap()
            }
        };
        call(Some(CallSession {
            id: "abc-1".into(),
            client: Some("claude-code".into()),
        }))
        .await;
        call(Some(CallSession {
            id: "abc-2".into(),
            client: None,
        }))
        .await;
        call(None).await;
        let calls = wait_lines(&dir.join("calls"), 3).await;
        assert!(
            calls[0].contains(
                r#""_meta":{"com.soflution.mcphub/session":{"client":"claude-code","id":"abc-1"}}"#
            ),
            "{}",
            calls[0]
        );
        assert!(
            calls[1].contains(r#""_meta":{"com.soflution.mcphub/session":{"id":"abc-2"}}"#),
            "{}",
            calls[1]
        );
        assert!(!calls[2].contains("_meta"), "{}", calls[2]);
        assert_eq!(call_session(), None, "hors d'un appel, aucune conversation");
        // Un serveur distant ne reçoit ni le dossier ni la conversation.
        let scoped = CALL_ROOT.scope(
            Some(PathBuf::from("/Users/moi/Projets/Client")),
            CALL_SESSION.scope(
                Some(CallSession {
                    id: "abc-3".into(),
                    client: None,
                }),
                async { (call_meta(false), call_meta(true)) },
            ),
        );
        let (local, distant) = scoped.await;
        assert!(
            local.is_some_and(
                |meta| meta.get(ROOTS_META).is_some() && meta.get(SESSION_META).is_some()
            )
        );
        // Il reçoit un jeton de progression, et rien d'autre.
        let distant = distant.expect("un serveur distant recoit un jeton de progression");
        let fields = distant.as_object().unwrap();
        assert_eq!(fields.len(), 1, "{}", distant);
        let first = fields["progressToken"].as_u64().unwrap();
        // Un jeton neuf à chaque appel.
        let next = call_meta(true).unwrap()["progressToken"].as_u64().unwrap();
        assert!(next > first, "{} puis {}", first, next);
        // Seule une adresse de bouclage écrite en chiffres reste sur cette machine.
        for local in [
            None,
            Some("http://127.0.0.1:7437/mcp"),
            Some("http://[::1]:7437/mcp"),
        ] {
            assert!(!leaves_this_machine(local), "{:?}", local);
        }
        for distant in [
            "https://mcp.example.com/mcp",
            "http://localhost:7437/mcp",
            "http://127.0.0.1.example.com/mcp",
            "http://192.168.1.20:7437/mcp",
            "pas une adresse",
        ] {
            assert!(leaves_this_machine(Some(distant)), "{}", distant);
        }
        kill_fake(&dir);
    }

    #[tokio::test]
    async fn le_dossier_de_la_session_suit_chaque_appel_et_roots_list_le_donne() {
        let dir = fake_dir("racines");
        let manager = started(&dir, "fake-racines", 10);
        manager.start_server("fake-racines").await.unwrap();
        let call = |root: Option<&str>| {
            let manager = manager.clone();
            let root = root.map(PathBuf::from);
            async move {
                CALL_ROOT
                    .scope(root, async move {
                        manager
                            .call_tool("fake-racines", "where", serde_json::json!({}))
                            .await
                    })
                    .await
                    .unwrap()
            }
        };

        call(Some("/tmp/Mon projet")).await;
        let calls = wait_lines(&dir.join("calls"), 1).await;
        assert!(
            calls[0].contains(r#""_meta":{"com.soflution.mcphub/roots":[{"name":"Mon projet","uri":"file:///tmp/Mon%20projet"}]}"#),
            "{}",
            calls[0]
        );
        let answers = wait_lines(&dir.join("answers"), 1).await;
        assert!(
            answers[0].contains(r#""id":99998"#) && answers[0].contains("file:///tmp/Mon%20projet"),
            "{}",
            answers[0]
        );
        // Le serveur a demandé son dossier : chaque projet a désormais son propre processus,
        // dont le dossier ne change jamais (deux conversations en parallèle ne s'emmêlent pas).
        let before = lines(&dir.join("pids")).len();
        // Only newly started instances advertise the extra tool. The policy lookup
        // must target the same project instance as the next call.
        std::fs::write(dir.join("grown"), "").unwrap();
        assert!(manager
            .live_tool("fake-racines", "extra")
            .await
            .unwrap()
            .is_none());
        let project_tool = CALL_ROOT
            .scope(
                Some(PathBuf::from("/tmp/Mon projet")),
                manager.live_tool("fake-racines", "extra"),
            )
            .await
            .unwrap();
        assert!(project_tool.is_some());
        call(Some("/tmp/Mon projet")).await;
        call(Some("/tmp/autre")).await;
        call(Some("/tmp/Mon projet")).await;
        let answers = wait_lines(&dir.join("answers"), 4).await;
        // Deux processus écrivent dans le même fichier : l'ordre entre eux n'est pas fixé.
        let count = |uri: &str| answers[1..].iter().filter(|a| a.contains(uri)).count();
        assert_eq!(count("file:///tmp/Mon%20projet"), 2, "{:?}", answers);
        assert_eq!(count("file:///tmp/autre"), 1, "{:?}", answers);
        assert_eq!(
            lines(&dir.join("pids")).len(),
            before + 2,
            "un processus par dossier, reutilise"
        );
        // Un avis par processus, au premier dossier reçu ; le retour sur un projet n'en
        // ajoute aucun.
        assert_eq!(
            lines(&dir.join("changed")).len(),
            3,
            "le dossier d'un processus ne change jamais"
        );
        // Une instance de dossier ne se désigne pas de l'extérieur.
        let tagged = format!("fake-racines#{}", root_tag(Path::new("/tmp/autre")));
        assert_eq!(manager.resolve_name(&tagged).await, None);

        call(None).await;
        let calls = wait_lines(&dir.join("calls"), 5).await;
        assert_eq!(
            calls.iter().filter(|c| !c.contains("_meta")).count(),
            1,
            "sans session connue, rien n'est ajouté : {:?}",
            calls
        );
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn nom_de_serveur_mal_tape() {
        assert_eq!(edit_distance("supabaze", "supabase"), 1);
        assert_eq!(edit_distance("depsnoar", "depsonar"), 2);
        let dir = fake_dir("noms");
        let mut configs = HashMap::new();
        for name in ["supabase", "depsonar", "github", "gitlab"] {
            configs.insert(name.to_string(), fake_config(&dir, &[], 5));
        }
        let manager = ChildManager::new(configs, 300_000, 5);
        assert_eq!(
            manager.closest_name("supabaze").await.as_deref(),
            Some("supabase")
        );
        assert_eq!(
            manager.closest_name("Depsnoar").await.as_deref(),
            Some("depsonar")
        );
        // github et gitlab sont tous deux proches de "gitlub" : ambigu, aucune correction.
        assert!(edit_distance("gitlub", "github") <= 2 && edit_distance("gitlub", "gitlab") <= 2);
        assert_eq!(manager.closest_name("gitlub").await, None);
        assert_eq!(manager.closest_name("abc").await, None);
        assert_eq!(manager.closest_name("supabase@acme").await, None);
    }

    #[test]
    fn serveur_de_fichiers_une_instance_par_projet() {
        let dir = fake_dir("fs-detecte");
        let mut fs = fake_config(&dir, &[], 5);
        fs.args = vec![
            "-y".into(),
            "@modelcontextprotocol/server-filesystem".into(),
        ];
        assert!(uses_roots("filesystem", &fs));
        assert!(!uses_roots(
            "autre-serveur-jamais-vu",
            &fake_config(&dir, &[], 5)
        ));
        assert_eq!(base_server("filesystem#3f2a01bc"), "filesystem");
        assert_eq!(base_server("github@acme#3f2a01bc"), "github@acme");
        assert_eq!(base_server("github"), "github");
        assert_ne!(root_tag(Path::new("/a")), root_tag(Path::new("/b")));
    }

    #[test]
    fn un_dossier_devient_une_racine_mcp() {
        assert_eq!(roots_value(None), serde_json::json!([]));
        assert_eq!(
            roots_value(Some(Path::new("/Users/moi/Projets/Café & co"))),
            serde_json::json!([{ "uri": "file:///Users/moi/Projets/Caf%C3%A9%20%26%20co", "name": "Café & co" }])
        );
        assert_eq!(call_root(), None, "hors d'un appel, aucun dossier");
    }

    #[tokio::test]
    async fn mort_de_l_enfant_deux_appels_en_vol_issue_inconnue() {
        let dir = fake_dir("mort");
        let manager = started(&dir, "fake-mort", 10);
        manager.start_server("fake-mort").await.unwrap();

        let first = spawn_call(&manager, "fake-mort", "hang", serde_json::json!({}));
        let second = spawn_call(&manager, "fake-mort", "hang", serde_json::json!({}));
        wait_lines(&dir.join("received"), 2).await;
        let began = Instant::now();
        kill_fake(&dir);

        for call in [first, second] {
            let err = call.await.unwrap().unwrap_err();
            assert!(is_unknown_outcome(&err), "{}", err);
        }
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "bloque {:?}",
            began.elapsed()
        );
        // Transmis : aucun des deux n'est rejoué, ni sur l'ancien processus ni sur un nouveau.
        assert_eq!(lines(&dir.join("pids")).len(), 1);
        assert_eq!(lines(&dir.join("received")).len(), 2);
        assert!(!manager.is_running("fake-mort").await);

        let ok = manager
            .call_tool("fake-mort", "read_x", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(ok["content"][0]["text"], "x");
        let received = lines(&dir.join("received"));
        assert_eq!(received.iter().filter(|l| l.starts_with("hang")).count(), 2);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn mort_de_l_enfant_appel_non_ecrit_relance_appel_ecrit_non() {
        let dir = fake_dir("mort-file");
        let manager = started(&dir, "fake-file", 20);
        manager.start_server("fake-file").await.unwrap();

        // `stall` est transmis, puis le serveur ne lit plus : le gros appel reste bloqué en
        // cours d'écriture (aucune ligne complète reçue), le petit attend son tour derrière.
        let sent = spawn_call(&manager, "fake-file", "stall", serde_json::json!({}));
        wait_lines(&dir.join("received"), 1).await;
        let pad = "x".repeat(200_000);
        let writing = spawn_call(
            &manager,
            "fake-file",
            "read_x",
            serde_json::json!({ "pad": pad }),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let queued = spawn_call(&manager, "fake-file", "read_x", serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(200)).await;
        kill_fake(&dir);

        let err = sent.await.unwrap().unwrap_err();
        assert!(is_unknown_outcome(&err), "{}", err);
        // Prouvés non envoyés : relancés une fois sur le processus redémarré.
        assert_eq!(writing.await.unwrap().unwrap()["content"][0]["text"], "x");
        assert_eq!(queued.await.unwrap().unwrap()["content"][0]["text"], "x");
        assert_eq!(lines(&dir.join("pids")).len(), 2, "un seul redemarrage");
        let received = lines(&dir.join("received"));
        assert_eq!(
            received.iter().filter(|l| l.starts_with("stall")).count(),
            1,
            "{:?}",
            received
        );
        assert_eq!(
            received.iter().filter(|l| l.starts_with("read_x")).count(),
            2,
            "{:?}",
            received
        );
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn delai_depasse_n_affecte_pas_l_autre_appel() {
        let dir = fake_dir("delai");
        let manager = started(&dir, "fake-delai", 2);
        manager.start_server("fake-delai").await.unwrap();

        let began = Instant::now();
        let (late, wait) = tokio::join!(
            manager.call_tool("fake-delai", "late", serde_json::json!({})),
            manager.call_tool("fake-delai", "wait", serde_json::json!({})),
        );
        let err = late.unwrap_err();
        assert!(is_unknown_outcome(&err), "{}", err);
        assert_eq!(wait.unwrap()["content"][0]["text"], "wait");
        assert!(
            began.elapsed() < Duration::from_millis(2800),
            "{:?}",
            began.elapsed()
        );
        assert!(
            manager.is_running("fake-delai").await,
            "un delai depasse ne tue pas le serveur"
        );

        // La réponse tardive de `late` arrive vers 3 s : elle est ignorée, le processus sert
        // toujours et l'appel suivant reçoit bien sa propre réponse.
        tokio::time::sleep(Duration::from_millis(3300).saturating_sub(began.elapsed())).await;
        let ok = manager
            .call_tool("fake-delai", "read_x", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(ok["content"][0]["text"], "x");
        assert_eq!(lines(&dir.join("pids")).len(), 1);
        let pool = manager.pool("fake-delai").await.unwrap();
        assert!(!pool.busy());
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn delai_depasse_avant_ecriture_rien_n_est_execute() {
        let dir = fake_dir("file");
        let manager = started(&dir, "fake-attente", 2);
        manager.start_server("fake-attente").await.unwrap();

        let sent = spawn_call(&manager, "fake-attente", "stall", serde_json::json!({}));
        wait_lines(&dir.join("received"), 1).await;
        let pad = "x".repeat(200_000);
        let writing = spawn_call(
            &manager,
            "fake-attente",
            "hang",
            serde_json::json!({ "pad": pad }),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let queued = spawn_call(&manager, "fake-attente", "hang", serde_json::json!({}));

        let err = sent.await.unwrap().unwrap_err();
        assert!(is_unknown_outcome(&err), "{}", err);
        // Écriture commencée : le serveur peut encore lire la ligne plus tard, issue inconnue.
        let err = writing.await.unwrap().unwrap_err();
        assert!(is_unknown_outcome(&err), "{}", err);
        // Jamais écrit, et ne le sera jamais : sans risque à relancer.
        let err = queued.await.unwrap().unwrap_err();
        assert!(is_not_sent(&err), "{}", err);
        assert_eq!(
            lines(&dir.join("pids")).len(),
            1,
            "aucun redemarrage, aucun rejeu"
        );
        assert_eq!(lines(&dir.join("received")).len(), 1);
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn vingt_premieres_requetes_un_seul_demarrage() {
        let dir = fake_dir("burst");
        let mut configs = HashMap::new();
        configs.insert("fake-burst".to_string(), fake_config(&dir, &[], 10));
        let manager = Arc::new(ChildManager::new(configs, 300_000, 10));

        let calls: Vec<_> = (0..20)
            .map(|_| {
                let m = manager.clone();
                tokio::spawn(async move {
                    m.call_tool("fake-burst", "read_x", serde_json::json!({}))
                        .await
                })
            })
            .collect();
        for call in calls {
            assert!(call.await.unwrap().is_ok());
        }
        assert_eq!(lines(&dir.join("pids")).len(), 1, "un seul processus lance");
        manager.stop_all().await;
    }

    #[tokio::test]
    async fn echec_initialisation_sans_orphelin() {
        let dir = fake_dir("hang");
        let mut configs = HashMap::new();
        configs.insert(
            "fake-hang".to_string(),
            fake_config(&dir, &[("FAKE_HANG_INIT", "1")], 1),
        );
        let manager = ChildManager::new(configs, 300_000, 1);

        assert!(manager.start_server("fake-hang").await.is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pids = lines(&dir.join("pids"));
        assert_eq!(pids.len(), 3, "trois tentatives");
        for pid in &pids {
            assert!(!alive(pid), "processus {} toujours vivant", pid);
        }
        // Les appels suivants réutilisent l'erreur récente au lieu de relancer trois essais.
        assert!(manager.start_server("fake-hang").await.is_err());
        assert_eq!(lines(&dir.join("pids")).len(), 3);
    }
}
