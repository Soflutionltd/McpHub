//! Code mode : l'agent envoie un petit programme JavaScript qui enchaîne plusieurs appels
//! d'outils (boucles, filtres, agrégations) et ne reçoit que le résultat final.
//!
//! Pourquoi : au lieu de 20 allers-retours outil par outil (chacun recopie de gros résultats
//! dans le contexte de l'IA), un seul appel `mcphub_run` fait le travail et renvoie un résumé.
//! C'est ce que font Cloudflare, Anthropic et Uber pour réduire les tokens.
//!
//! Sécurité : le code tourne dans un sous-processus dédié `McpHub _codemode` avec le moteur
//! QuickJS-NG embarqué (zéro dépendance à Node.js, aucune API fichiers/réseau/processus,
//! plafond mémoire 64 Mo, pile 512 Ko, interruption CPU à l'échéance) et, sur macOS, sous
//! `sandbox-exec` sans réseau ni écriture. Son seul accès au monde passe par `mcp.call` /
//! `mcp.search`, relayés par McpHub et donc soumis aux permissions, à la quarantaine, aux
//! profils et au journal d'audit.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rquickjs::function::Async as JsAsync;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Function, Promise};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

/// Plafond mémoire du moteur QuickJS-NG par exécution (64 Mo).
const MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
/// Plafond de pile d'appels QuickJS-NG (512 Ko).
const STACK_LIMIT_BYTES: usize = 512 * 1024;

/// Bootstrap ES2020 exécuté dans QuickJS-NG : aucune variable globale ajoutée, seul `mcp`
/// (gelé) et `console` (capture bornée) sont passés à la fonction asynchrone utilisateur.
const RUNNER_JS: &str = r#"(function(rpc) {
  const logs = [];
  let logSize = 0;

  function fmt(v) {
    if (typeof v === "string") return v;
    try { return JSON.stringify(v); } catch { return String(v); }
  }

  const capture = (...args) => {
    if (logSize >= 20000) return;
    const line = args.map(fmt).join(" ").slice(0, 2000);
    logs.push(line);
    logSize += line.length;
  };

  async function request(kind, payload) {
    const raw = await rpc(kind, JSON.stringify(payload));
    const reply = JSON.parse(raw);
    if (!reply.ok) {
      throw new Error(typeof reply.error === "string" ? reply.error : JSON.stringify(reply.error ?? "erreur"));
    }
    return reply.result;
  }

  const RESERVED_PROPS = new Set([
    "then", "catch", "finally", "toJSON", "valueOf", "toString",
    "constructor", "prototype", "__proto__"
  ]);

  const mcpBase = Object.freeze({
    call: (server, tool, args = {}) => {
      if (typeof server !== "string" || typeof tool !== "string") {
        return Promise.reject(new Error("mcp.call(server, tool, args) : server et tool doivent etre des chaines"));
      }
      return request("call", { server, tool, args: args ?? {} });
    },
    search: (query, server) => {
      const payload = server === undefined
        ? { query: String(query ?? "") }
        : { query: String(query ?? ""), server };
      return request("search", payload);
    },
  });

  const serverProxy = (server) => new Proxy(Object.create(null), {
    get(_, tool) {
      if (typeof tool !== "string" || RESERVED_PROPS.has(tool)) return undefined;
      return (args = {}) => mcpBase.call(server, tool, args);
    },
  });

  const mcp = new Proxy(mcpBase, {
    get(target, prop, receiver) {
      if (prop in target) return Reflect.get(target, prop, receiver);
      if (typeof prop !== "string" || RESERVED_PROPS.has(prop)) return undefined;
      return serverProxy(prop);
    },
  });

  const sandboxConsole = Object.freeze({
    log: capture,
    info: capture,
    warn: capture,
    error: capture,
  });

  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;

  return async (code) => {
    try {
      const fn = new AsyncFunction("mcp", "console", String(code ?? ""));
      const result = await fn(mcp, sandboxConsole);
      const out = result === undefined ? null : result;
      const encoded = JSON.stringify(out ?? null) ?? "null";
      if (encoded.length > 1000000) {
        return JSON.stringify({
          t: "error",
          message: "resultat trop volumineux (" + encoded.length + " caracteres) : renvoyer un resume",
          logs,
        });
      }
      return JSON.stringify({ t: "done", result: out, logs });
    } catch (e) {
      const msg = e && e.stack ? String(e.stack) : (e && e.message ? String(e.message) : String(e));
      return JSON.stringify({ t: "error", message: msg, logs });
    }
  };
})"#;

/// Profil SBPL du sous-processus sur macOS : ni réseau, ni écriture, ni lecture des secrets,
/// ni exécution d'un autre programme que le binaire McpHub lui-même.
#[cfg(target_os = "macos")]
fn sandbox_profile(exe: &Path) -> String {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    let q = |p: &str| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\""));
    let exe_q = q(&exe.to_string_lossy());
    let mut denied: Vec<String> = crate::sandbox::SECRET_DIRS
        .iter()
        .map(|d| format!("(subpath {})", q(&format!("{}/{}", home, d))))
        .collect();
    denied.extend(
        crate::sandbox::SECRET_FILES
            .iter()
            .map(|f| format!("(literal {})", q(&format!("{}/{}", home, f)))),
    );
    denied.push(format!(
        "(subpath {})",
        q(&format!("{}/Library/Keychains", home))
    ));
    denied.extend(crate::instance::sandbox_hub_rules(&home));
    format!(
        "(version 1)(allow default)(deny network*)(deny file-write*)(allow file-write-data (literal \"/dev/null\"))(deny file-read* {})(allow file-read-data (literal {}))(deny process-exec*)(allow process-exec (literal {}))",
        denied.join(" "),
        exe_q,
        exe_q,
    )
}

/// Taille maximale d'une ligne de protocole venant du code (4 Mo).
pub const MAX_LINE: usize = 4 * 1024 * 1024;

/// Erreur de `read_line_limited` quand une ligne dépasse le plafond.
pub const LINE_TOO_LONG: &str = "ligne trop longue";

/// Lit une ligne sans jamais dépasser `max` octets (protège la mémoire du démon).
pub async fn read_line_limited<R: tokio::io::AsyncBufRead + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<Option<String>, String> {
    use tokio::io::AsyncBufReadExt;
    let mut out: Vec<u8> = Vec::new();
    loop {
        let buf = r.fill_buf().await.map_err(|e| e.to_string())?;
        if buf.is_empty() {
            return Ok(if out.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&out).to_string())
            });
        }
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            if out.len() + pos > max {
                return Err(LINE_TOO_LONG.into());
            }
            out.extend_from_slice(&buf[..pos]);
            r.consume(pos + 1);
            return Ok(Some(String::from_utf8_lossy(&out).to_string()));
        }
        let n = buf.len();
        if out.len() + n > max {
            return Err(LINE_TOO_LONG.into());
        }
        out.extend_from_slice(buf);
        r.consume(n);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodeModeConfig {
    pub enabled: bool,
    /// Legacy setting retained for config backwards compatibility (ignored: QuickJS-NG is built in).
    pub node: Option<String>,
    pub timeout_secs: u64,
    pub max_calls: usize,
}

impl Default for CodeModeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            node: None,
            timeout_secs: 60,
            max_calls: 100,
        }
    }
}

pub fn parse(settings: Option<&Value>) -> CodeModeConfig {
    let mut c = CodeModeConfig::default();
    let Some(v) = settings.and_then(|s| s.get("codeMode")) else {
        return c;
    };
    if let Some(b) = v.as_bool() {
        c.enabled = b;
        return c;
    }
    if let Some(b) = v.get("enabled").and_then(|x| x.as_bool()) {
        c.enabled = b;
    }
    if let Some(n) = v.get("node").and_then(|x| x.as_str()) {
        c.node = Some(n.to_string());
    }
    if let Some(t) = v.get("timeoutSecs").and_then(|x| x.as_u64()) {
        c.timeout_secs = t.clamp(5, 300);
    }
    if let Some(m) = v.get("maxCalls").and_then(|x| x.as_u64()) {
        c.max_calls = (m as usize).clamp(1, 1000);
    }
    c
}

/// Handle vers une exécution isolée de `mcphub_run` (sous-processus `McpHub _codemode`, ou
/// thread dédié en tests unitaires quand `current_exe` est le harnais `cargo test`).
pub struct CodeModeProcess {
    pub stdin: Box<dyn AsyncWrite + Unpin + Send>,
    pub stdout: Option<Box<dyn AsyncRead + Unpin + Send>>,
    pub stderr: Option<tokio::process::ChildStderr>,
    child: Option<tokio::process::Child>,
}

impl CodeModeProcess {
    pub async fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill().await;
        }
    }
}

/// Lance un sous-processus `McpHub _codemode` isolé (sous `sandbox-exec` sur macOS).
pub fn spawn() -> std::io::Result<CodeModeProcess> {
    #[cfg(test)]
    if !is_mcphub_binary(&std::env::current_exe().unwrap_or_default()) {
        return Ok(spawn_in_process_for_tests());
    }
    let exe = std::env::current_exe()?;
    spawn_binary(&exe)
}

#[cfg(test)]
fn is_mcphub_binary(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("McpHub"))
}

#[cfg(test)]
fn spawn_in_process_for_tests() -> CodeModeProcess {
    let (parent_in, worker_in) = tokio::io::duplex(256 * 1024);
    let (worker_out, parent_out) = tokio::io::duplex(256 * 1024);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("codemode test runtime");
        rt.block_on(run_worker(worker_in, worker_out));
    });
    CodeModeProcess {
        stdin: Box::new(parent_in),
        stdout: Some(Box::new(parent_out)),
        stderr: None,
        child: None,
    }
}

fn spawn_binary(exe: &Path) -> std::io::Result<CodeModeProcess> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let sandbox = std::path::PathBuf::from("/usr/bin/sandbox-exec");
        if sandbox.exists() {
            let mut c = tokio::process::Command::new(sandbox);
            c.arg("-p").arg(sandbox_profile(exe)).arg(exe);
            c
        } else {
            tokio::process::Command::new(exe)
        }
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = tokio::process::Command::new(exe);

    cmd.arg("_codemode")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "codemode stdin indisponible",
        )
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "codemode stdout indisponible",
        )
    })?;
    let stderr = child.stderr.take();
    Ok(CodeModeProcess {
        stdin: Box::new(stdin),
        stdout: Some(Box::new(stdout)),
        stderr,
        child: Some(child),
    })
}

/// Point d'entrée CLI interne `McpHub _codemode` : tourne sur un runtime Tokio mono-thread
/// sans toucher à `HOME` ni à `~/.McpHub`.
pub fn run_worker_cli() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("[McpHub][codemode] cannot start worker runtime: {}", error);
            return 1;
        }
    };
    runtime.block_on(run_worker(tokio::io::stdin(), tokio::io::stdout()));
    // `tokio::io::stdin()` parks a blocking reader thread until EOF; exit immediately once
    // stdout has been flushed instead of waiting for the parent to close stdin.
    runtime.shutdown_background();
    0
}

type PendingMap = Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<String>>>>;

/// Exécute un script reçu sur `reader` (`{"t":"start","code":...}`) dans QuickJS-NG et écrit
/// les requêtes `call`/`search` puis le résultat `done`/`error` en NDJSON sur `writer`.
pub async fn run_worker<R, W>(reader: R, mut writer: W)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut lines = tokio::io::BufReader::new(reader);
    let first = match read_line_limited(&mut lines, MAX_LINE).await {
        Ok(Some(line)) => line,
        _ => return,
    };
    let Ok(start_msg) = serde_json::from_str::<Value>(&first) else {
        return;
    };
    if start_msg.get("t").and_then(Value::as_str) != Some("start") {
        return;
    }
    let code = start_msg
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let timeout_secs = start_msg
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .clamp(1, 300);

    let (tx_out, mut rx_out) = tokio::sync::mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(mut line) = rx_out.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let pending_reader = Arc::clone(&pending);
    let reader_task = tokio::spawn(async move {
        while let Ok(Some(line)) = read_line_limited(&mut lines, MAX_LINE).await {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let sender = pending_reader
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&id));
            if let Some(tx) = sender {
                let _ = tx.send(line);
            }
        }
        if let Ok(mut map) = pending_reader.lock() {
            map.clear();
        }
    });

    let final_line = execute_in_quickjs(code, timeout_secs, tx_out.clone(), pending).await;
    let _ = tx_out.send(final_line);
    drop(tx_out);
    let _ = writer_task.await;
    reader_task.abort();
}

async fn execute_in_quickjs(
    code: String,
    timeout_secs: u64,
    tx_out: tokio::sync::mpsc::UnboundedSender<String>,
    pending: PendingMap,
) -> String {
    let rt = match AsyncRuntime::new() {
        Ok(rt) => rt,
        Err(e) => {
            return serde_json::json!({
                "t": "error",
                "message": format!("initialisation QuickJS impossible : {}", e),
                "logs": [],
            })
            .to_string();
        }
    };
    rt.set_memory_limit(MEMORY_LIMIT_BYTES).await;
    rt.set_max_stack_size(STACK_LIMIT_BYTES).await;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_flag = Arc::clone(&timed_out);
    rt.set_interrupt_handler(Some(Box::new(move || {
        if Instant::now() >= deadline {
            timed_out_flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    })))
    .await;

    let ctx = match AsyncContext::full(&rt).await {
        Ok(ctx) => ctx,
        Err(e) => {
            return serde_json::json!({
                "t": "error",
                "message": format!("contexte QuickJS impossible : {}", e),
                "logs": [],
            })
            .to_string();
        }
    };

    let next_id = Arc::new(AtomicU64::new(1));
    let run_result: Result<String, String> = match ctx
        .async_with(async |ctx| {
            let tx_rpc = tx_out.clone();
            let pending_rpc = Arc::clone(&pending);
            let next_id_rpc = Arc::clone(&next_id);

            let rpc_fn = Function::new(
                ctx.clone(),
                JsAsync(move |kind: String, payload_json: String| {
                    let tx = tx_rpc.clone();
                    let pending = Arc::clone(&pending_rpc);
                    let id = next_id_rpc.fetch_add(1, Ordering::Relaxed);
                    async move {
                        let mut envelope = match serde_json::from_str::<Value>(&payload_json) {
                            Ok(Value::Object(map)) => map,
                            _ => serde_json::Map::new(),
                        };
                        envelope.insert("t".into(), Value::String(kind));
                        envelope.insert("id".into(), Value::from(id));
                        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                        if let Ok(mut map) = pending.lock() {
                            map.insert(id, reply_tx);
                        }
                        let serialized = Value::Object(envelope).to_string();
                        if tx.send(serialized).is_err() {
                            if let Ok(mut map) = pending.lock() {
                                map.remove(&id);
                            }
                            return serde_json::json!({
                                "ok": false,
                                "error": "connexion fermee",
                            })
                            .to_string();
                        }
                        match reply_rx.await {
                            Ok(reply_line) => reply_line,
                            Err(_) => serde_json::json!({
                                "ok": false,
                                "error": "connexion fermee",
                            })
                            .to_string(),
                        }
                    }
                }),
            )
            .catch(&ctx)
            .map_err(format_caught_error)?;

            let factory: Function = ctx
                .eval(RUNNER_JS)
                .catch(&ctx)
                .map_err(format_caught_error)?;
            let runner: Function = factory
                .call((rpc_fn,))
                .catch(&ctx)
                .map_err(format_caught_error)?;
            let promise: Promise = runner
                .call((code,))
                .catch(&ctx)
                .map_err(format_caught_error)?;
            promise
                .into_future::<String>()
                .await
                .catch(&ctx)
                .map_err(format_caught_error)
        })
        .await
    {
        Ok(res) => res,
        Err(e) => Err(e.to_string()),
    };

    drop(ctx);
    drop(rt);

    match run_result {
        Ok(json_line) => json_line,
        Err(message) => {
            let clean = if timed_out.load(Ordering::Relaxed)
                || message.to_ascii_lowercase().contains("interrupted")
            {
                format!("temps depasse ({} s)", timeout_secs)
            } else if message.to_ascii_lowercase().contains("out of memory") {
                format!(
                    "memoire depassee ({} Mo)",
                    MEMORY_LIMIT_BYTES / (1024 * 1024)
                )
            } else {
                message
            };
            serde_json::json!({
                "t": "error",
                "message": clean,
                "logs": [],
            })
            .to_string()
        }
    }
}

fn format_caught_error(err: CaughtError<'_>) -> String {
    match err {
        CaughtError::Exception(ex) => {
            if let Some(msg) = ex.message() {
                msg
            } else {
                ex.to_string()
            }
        }
        CaughtError::Value(val) => format!("{:?}", val),
        CaughtError::Error(e) => e.to_string(),
    }
}

/// Résultat d'outil MCP simplifié pour le code : `structuredContent` s'il existe, sinon le
/// texte (converti en JSON s'il en est), sinon le contenu brut.
pub fn simplify_result(v: &Value) -> Value {
    if let Some(s) = v.get("structuredContent") {
        return s.clone();
    }
    if let Some(items) = v.get("content").and_then(|c| c.as_array()) {
        let texts: Vec<&str> = items
            .iter()
            .filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|i| i.get("text").and_then(|t| t.as_str()))
            .collect();
        if texts.len() == items.len() && !texts.is_empty() {
            let joined = texts.join("\n");
            return serde_json::from_str(&joined).unwrap_or(Value::String(joined));
        }
        return Value::Array(items.clone());
    }
    v.clone()
}

/// Règles de projet appliquées à une exécution de `mcphub_run` (argument `policy`, ajouté par
/// le client McpHub, pas par le modèle). Les noms de serveur sont comparés après la même
/// normalisation que la résolution des serveurs : ni la casse, ni les tirets, ni les
/// underscores ne permettent de contourner une règle.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunPolicy {
    /// Présent : seuls ces serveurs sont joignables.
    allowed: Option<HashSet<String>>,
    /// Toujours refusés, même s'ils figurent dans `allowed`.
    denied: HashSet<String>,
    /// Par serveur : arguments dont la valeur, si elle est fournie, doit être celle-ci.
    pinned: HashMap<String, serde_json::Map<String, Value>>,
    /// Par serveur : arguments pour lesquels le projet ne déclare aucune valeur.
    refused: HashMap<String, Vec<RefusedArg>>,
}

/// Argument qu'un appel ne doit pas porter : le projet n'en déclare aucune valeur.
#[derive(Debug, Clone, PartialEq)]
struct RefusedArg {
    /// Nom normalisé de l'argument.
    key: String,
    /// Absent : tous les outils du serveur.
    tools: Option<HashSet<String>>,
    /// Refus rendu au script : ce qui manque et où l'ajouter.
    message: String,
}

impl RefusedArg {
    fn from_json(server: &str, value: &Value) -> Result<Self, String> {
        let invalid = || {
            format!(
                "refused_args for server \"{}\" must be an array of {{ argument, message, tools? }}",
                server
            )
        };
        let object = value.as_object().ok_or_else(invalid)?;
        if object
            .keys()
            .any(|k| !["argument", "message", "tools"].contains(&k.as_str()))
        {
            return Err(invalid());
        }
        let text = |name: &str| {
            object
                .get(name)
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
        };
        let key = text("argument").map(normalize_arg_key).unwrap_or_default();
        let message = text("message").unwrap_or_default().to_string();
        if key.is_empty() || message.is_empty() {
            return Err(invalid());
        }
        let tools = match object.get("tools") {
            None => None,
            Some(tools) => Some(
                tools
                    .as_array()
                    .filter(|names| !names.is_empty())
                    .and_then(|names| {
                        names
                            .iter()
                            .map(|name| name.as_str().filter(|n| !n.is_empty()).map(String::from))
                            .collect::<Option<HashSet<String>>>()
                    })
                    .ok_or_else(invalid)?,
            ),
        };
        Ok(Self {
            key,
            tools,
            message,
        })
    }
}

fn policy_server_list(
    policy: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<HashSet<String>>, String> {
    let Some(value) = policy.get(key) else {
        return Ok(None);
    };
    let Some(items) = value.as_array() else {
        return Err(format!("{} must be an array of server names", key));
    };
    let mut names = HashSet::new();
    for item in items {
        let name = item
            .as_str()
            .map(crate::proxy::normalize_server_key)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("{} must be an array of server names", key))?;
        names.insert(name);
    }
    Ok(Some(names))
}

impl RunPolicy {
    /// Tout écart de forme est une erreur (clé inconnue comprise) : une règle mal écrite ne
    /// doit jamais être ignorée en silence.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let Some(object) = value.as_object() else {
            return Err("policy must be an object".into());
        };
        if let Some(unknown) = object.keys().find(|k| !POLICY_KEYS.contains(&k.as_str())) {
            return Err(format!("unknown policy key \"{}\"", unknown));
        }
        let mut policy = Self {
            allowed: policy_server_list(object, "allowed_servers")?,
            denied: policy_server_list(object, "denied_servers")?.unwrap_or_default(),
            pinned: HashMap::new(),
            refused: HashMap::new(),
        };
        if let Some(pinned) = object.get("pinned_args") {
            let Some(servers) = pinned.as_object() else {
                return Err("pinned_args must be an object of { server: { key: value } }".into());
            };
            for (server, args) in servers {
                let key = crate::proxy::normalize_server_key(server);
                let Some(args) = args.as_object().filter(|_| !key.is_empty()) else {
                    return Err(format!(
                        "pinned_args for server \"{}\" must be an object",
                        server
                    ));
                };
                if policy.pinned.insert(key, args.clone()).is_some() {
                    return Err(format!("pinned_args names server \"{}\" twice", server));
                }
            }
        }
        if let Some(refused) = object.get("refused_args") {
            let Some(servers) = refused.as_object() else {
                return Err("refused_args must be an object of { server: [ ... ] }".into());
            };
            for (server, items) in servers {
                let key = crate::proxy::normalize_server_key(server);
                let Some(items) = items.as_array().filter(|_| !key.is_empty()) else {
                    return Err(format!(
                        "refused_args for server \"{}\" must be an array",
                        server
                    ));
                };
                let items = items
                    .iter()
                    .map(|item| RefusedArg::from_json(server, item))
                    .collect::<Result<Vec<_>, _>>()?;
                if policy.refused.insert(key, items).is_some() {
                    return Err(format!("refused_args names server \"{}\" twice", server));
                }
            }
        }
        Ok(policy)
    }

    /// Le serveur est-il joignable sous cette règle ?
    pub fn check_server(&self, server: &str) -> Result<(), String> {
        let key = crate::proxy::normalize_server_key(server);
        let allowed = self.allowed.as_ref().is_none_or(|list| list.contains(&key));
        if self.denied.contains(&key) || !allowed {
            return Err(format!(
                "Server \"{}\" is not allowed by the project policy.",
                server
            ));
        }
        Ok(())
    }

    /// Contrôle d'un `mcp.call` : serveur joignable, et aucun argument épinglé contredit.
    /// Un argument épinglé absent de l'appel n'est pas ajouté : l'appel part tel quel.
    pub fn check_call(&self, server: &str, args: &Value) -> Result<(), String> {
        self.check_server(server)?;
        let Some(pinned) = self.pinned.get(&crate::proxy::normalize_server_key(server)) else {
            return Ok(());
        };
        for (key, expected) in pinned {
            if !pinned_value_respected(args, &normalize_arg_key(key), expected) {
                return Err(format!("{} mismatch for server \"{}\"", key, server));
            }
        }
        Ok(())
    }

    /// Contrôle complet d'un `mcp.call` : `check_call`, puis les arguments sans valeur déclarée
    /// par le projet. Un tel argument, fourni à n'importe quelle profondeur et quelle que soit
    /// son écriture, refuse l'appel avec le message de la règle ; absent ou `null`, il passe.
    /// Noms des arguments épinglés ou refusés pour ce serveur : McpHub ne renomme jamais un
    /// argument inconnu vers l'un d'eux (le contrôle ci-dessous porte sur les noms reçus).
    pub fn pinned_names(&self, server: &str) -> Vec<String> {
        let key = crate::proxy::normalize_server_key(server);
        let pinned = self
            .pinned
            .get(&key)
            .into_iter()
            .flat_map(|m| m.keys().cloned());
        let refused = self
            .refused
            .get(&key)
            .into_iter()
            .flatten()
            .map(|rule| rule.key.clone());
        pinned.chain(refused).collect()
    }

    pub fn check_tool_call(&self, server: &str, tool: &str, args: &Value) -> Result<(), String> {
        self.check_call(server, args)?;
        let refused = self
            .refused
            .get(&crate::proxy::normalize_server_key(server));
        for rule in refused.into_iter().flatten() {
            let applies = rule.tools.as_ref().is_none_or(|tools| tools.contains(tool));
            if applies && carries_argument(args, &rule.key) {
                return Err(rule.message.clone());
            }
        }
        Ok(())
    }

    /// Résultats de `mcp.search` : seuls les outils de serveurs joignables restent. Un
    /// résultat sans serveur lisible est retiré.
    pub fn filter_search_results(&self, results: &Value, limit: usize) -> Value {
        let kept = results
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|item| {
                        item.get("server")
                            .and_then(|s| s.as_str())
                            .is_some_and(|server| self.check_server(server).is_ok())
                    })
                    .take(limit)
                    .cloned()
                    .collect::<Vec<Value>>()
            })
            .unwrap_or_default();
        Value::Array(kept)
    }
}

/// Clés reconnues d'une règle de projet. `tool_definition` les annonce : le client n'envoie
/// une clé qu'à un moteur qui la déclare.
const POLICY_KEYS: [&str; 4] = [
    "allowed_servers",
    "denied_servers",
    "pinned_args",
    "refused_args",
];

/// Vrai si un argument de ce nom porte une valeur autre que `null`, à n'importe quelle profondeur.
fn carries_argument(value: &Value, normalized_key: &str) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, child)| {
            (normalize_arg_key(key) == normalized_key && !child.is_null())
                || carries_argument(child, normalized_key)
        }),
        Value::Array(items) => items
            .iter()
            .any(|item| carries_argument(item, normalized_key)),
        _ => false,
    }
}

/// `project_id`, `projectId` et `Project-ID` désignent le même argument.
fn normalize_arg_key(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Faux dès qu'un argument du même nom, à n'importe quelle profondeur et quelle que soit
/// son écriture, porte une autre valeur que celle du projet. Une clé absente passe.
fn pinned_value_respected(value: &Value, normalized_key: &str, expected: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().all(|(key, child)| {
            (normalize_arg_key(key) != normalized_key || child == expected)
                && pinned_value_respected(child, normalized_key, expected)
        }),
        Value::Array(items) => items
            .iter()
            .all(|item| pinned_value_respected(item, normalized_key, expected)),
        _ => true,
    }
}

/// Résultat de `mcphub_run` renvoyé à l'appelant. `"policy": "enforced"` n'apparaît que si une
/// règle de projet a été fournie et appliquée à cette exécution. `"raw_child_bytes"` cumule la
/// taille brute des réponses enfants consommées dans la sandbox (pour mesurer les économies).
pub fn run_payload(
    calls: usize,
    duration_ms: u64,
    logs: Value,
    policy_enforced: bool,
    raw_child_bytes: u64,
) -> Value {
    let mut payload =
        serde_json::json!({ "calls": calls, "duration_ms": duration_ms, "logs": logs });
    if policy_enforced {
        payload["policy"] = serde_json::json!("enforced");
    }
    if raw_child_bytes > 0 {
        payload["raw_child_bytes"] = serde_json::json!(raw_child_bytes);
    }
    payload
}

pub fn tool_definition() -> Value {
    serde_json::json!({
        "name": "mcphub_run",
        "description": "Run JavaScript that chains several MCP tool calls and returns only the final result (saves tokens on multi-step or bulk work). Inside the code: `await mcp.call(server, tool, args)` or `await mcp.<server>.<tool>(args)` returns the tool result (structuredContent, or parsed JSON text), `await mcp.search(query, server?)` finds tools, `console.log` is captured, and `return` gives the output. Async top-level code. No filesystem, network or require. Same permissions as mcphub_call.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Body of an async function, e.g. const p = await mcp.call('supabase','list_projects',{}); return p.length;"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Max run time in seconds (5 to 300).",
                    "minimum": 5,
                    "maximum": 300
                },
                "policy": {
                    "type": "object",
                    "description": "Set by the McpHub client, not by the model.",
                    "properties": POLICY_KEYS.iter().map(|key| (key.to_string(), serde_json::json!({}))).collect::<serde_json::Map<String, Value>>()
                },
                "_mcphub_context": {
                    "type": "object",
                    "description": "Set by the McpHub client (working_dir, cwd): tenant isolation. Never set by hand."
                }
            },
            "required": ["code"]
        },
        "annotations": { "title": "Run code over MCP tools", "openWorldHint": true }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn simplification_des_resultats() {
        assert_eq!(
            simplify_result(&json!({"structuredContent": {"a": 1}, "content": []})),
            json!({"a": 1})
        );
        assert_eq!(
            simplify_result(&json!({"content": [{"type":"text","text":"[1,2]"}]})),
            json!([1, 2])
        );
        assert_eq!(
            simplify_result(&json!({"content": [{"type":"text","text":"bonjour"}]})),
            json!("bonjour")
        );
    }

    fn policy(value: Value) -> RunPolicy {
        RunPolicy::from_json(&value).expect("policy valide")
    }

    #[test]
    fn policy_allowed_servers() {
        let p = policy(json!({"allowed_servers": ["supabase", "Cloudflare-Docs"]}));
        assert!(p.check_call("supabase", &json!({})).is_ok());
        assert_eq!(
            p.check_call("github", &json!({})).unwrap_err(),
            "Server \"github\" is not allowed by the project policy."
        );
        // Meme normalisation que la resolution des serveurs : casse, tirets, underscores.
        assert!(p.check_call("SUPABASE", &json!({})).is_ok());
        assert!(p.check_call("cloudflare_docs", &json!({})).is_ok());
        assert!(
            p.check_call("mcphub", &json!({})).is_err(),
            "les outils internes aussi"
        );
        assert!(p.check_call("", &json!({})).is_err());
        // Liste vide : rien n'est joignable.
        assert!(policy(json!({"allowed_servers": []}))
            .check_server("supabase")
            .is_err());
        // Sans policy de serveurs : tout passe.
        assert!(policy(json!({}))
            .check_call("github", &json!({"a": 1}))
            .is_ok());
    }

    #[test]
    fn policy_denied_servers() {
        let p = policy(json!({"denied_servers": ["stripe"]}));
        assert!(p.check_call("supabase", &json!({})).is_ok());
        for alias in ["stripe", "Stripe", "STRIPE", "s-tripe", "stri_pe"] {
            assert_eq!(
                p.check_call(alias, &json!({})).unwrap_err(),
                format!("Server \"{}\" is not allowed by the project policy.", alias)
            );
        }
        // Refuse meme s'il figure aussi dans allowed_servers.
        let p = policy(
            json!({"allowed_servers": ["stripe", "supabase"], "denied_servers": ["stripe"]}),
        );
        assert!(p.check_server("stripe").is_err());
        assert!(p.check_server("supabase").is_ok());
    }

    #[test]
    fn policy_pinned_args() {
        let p = policy(json!({"pinned_args": {"supabase": {"project_id": "xyz"}}}));
        assert!(p
            .check_call(
                "supabase",
                &json!({"project_id": "xyz", "query": "select 1"})
            )
            .is_ok());
        assert_eq!(
            p.check_call("supabase", &json!({"project_id": "autre"}))
                .unwrap_err(),
            "project_id mismatch for server \"supabase\""
        );
        assert!(p
            .check_call("Supa-Base", &json!({"project_id": "autre"}))
            .is_err());
        assert!(p
            .check_call("supabase", &json!({"project_id": null}))
            .is_err());
        // Cle absente : l'appel passe tel quel.
        assert!(p
            .check_call("supabase", &json!({"query": "select 1"}))
            .is_ok());
        assert!(p.check_call("supabase", &json!(null)).is_ok());
        // Les autres serveurs ne sont pas concernes.
        assert!(p
            .check_call("github", &json!({"project_id": "autre"}))
            .is_ok());
        // Une autre ecriture de la cle, ou une cle imbriquee, ne contourne pas la regle.
        assert!(p
            .check_call("supabase", &json!({"projectId": "autre"}))
            .is_err());
        assert!(p
            .check_call("supabase", &json!({"Project-ID": "autre"}))
            .is_err());
        assert!(p
            .check_call("supabase", &json!({"options": {"project_id": "autre"}}))
            .is_err());
        assert!(p
            .check_call(
                "supabase",
                &json!({"batch": [{"projectId": "xyz"}, {"projectId": "autre"}]})
            )
            .is_err());
        assert!(p
            .check_call(
                "supabase",
                &json!({"projectId": "xyz", "options": {"project_id": "xyz"}})
            )
            .is_ok());
    }

    #[test]
    fn policy_filtre_les_resultats_de_recherche() {
        let results = json!([
            {"server": "supabase", "tool": "list_tables"},
            {"server": "stripe", "tool": "list_customers"},
            {"server": "Supabase", "tool": "execute_sql"},
            {"server": "github", "tool": "list_issues"},
            {"tool": "sans_serveur"},
            "texte"
        ]);
        let allowed = policy(
            json!({"allowed_servers": ["supabase", "stripe"], "denied_servers": ["stripe"]}),
        );
        assert_eq!(
            allowed.filter_search_results(&results, 10),
            json!([
                {"server": "supabase", "tool": "list_tables"},
                {"server": "Supabase", "tool": "execute_sql"}
            ])
        );
        assert_eq!(
            allowed
                .filter_search_results(&results, 1)
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let denied = policy(json!({"denied_servers": ["stripe"]}));
        let kept = denied.filter_search_results(&results, 10);
        assert_eq!(kept.as_array().unwrap().len(), 3);
        assert!(kept
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["server"] != "stripe"));
        // Une reponse qui n'est pas une liste ne laisse rien passer.
        assert_eq!(
            allowed.filter_search_results(&json!({"available_servers": ["github"]}), 10),
            json!([])
        );
        // Filtre `server` de mcp.search hors liste : erreur.
        assert!(allowed.check_server("github").is_err());
        assert!(allowed.check_server("stripe").is_err());
    }

    #[test]
    fn policy_refused_args() {
        let p = policy(json!({"refused_args": {
            "supabase": [{"argument": "project_id", "message": "No Supabase project is declared for demo."}],
            "app-store-connect": [{"argument": "appId", "message": "No App Store app is declared for demo."}],
            "cf-orchestrator": [{"argument": "cf_project_name", "tools": ["add_project"], "message": "No Cloudflare project is declared for demo."}]
        }}));
        // L'argument fourni est refuse avec le message de la regle, quels que soient son
        // ecriture, sa profondeur et l'ecriture du serveur.
        for args in [
            json!({"project_id": "xyz"}),
            json!({"projectId": "xyz"}),
            json!({"options": [{"Project-ID": 0}]}),
        ] {
            for server in ["supabase", "Supa_Base"] {
                assert_eq!(
                    p.check_tool_call(server, "execute_sql", &args).unwrap_err(),
                    "No Supabase project is declared for demo."
                );
            }
        }
        // Absent ou null : l'appel passe tel quel.
        assert!(p
            .check_tool_call("supabase", "execute_sql", &json!({"query": "select 1"}))
            .is_ok());
        assert!(p
            .check_tool_call("supabase", "execute_sql", &json!({"project_id": null}))
            .is_ok());
        assert!(p
            .check_tool_call("supabase", "execute_sql", &json!(null))
            .is_ok());
        assert_eq!(
            p.check_tool_call("App_Store_Connect", "list_builds", &json!({"app_id": "1"}))
                .unwrap_err(),
            "No App Store app is declared for demo."
        );
        // Limitee a certains outils, la regle laisse passer les autres.
        assert_eq!(
            p.check_tool_call(
                "cf-orchestrator",
                "add_project",
                &json!({"cf_project_name": "x"})
            )
            .unwrap_err(),
            "No Cloudflare project is declared for demo."
        );
        assert!(p
            .check_tool_call(
                "cf-orchestrator",
                "deploy_status",
                &json!({"cf_project_name": "x"})
            )
            .is_ok());
        // Les autres serveurs ne sont pas concernes.
        assert!(p
            .check_tool_call("github", "list", &json!({"project_id": "xyz"}))
            .is_ok());
        // Les autres regles restent appliquees par le meme controle.
        let both = policy(json!({
            "pinned_args": {"supabase": {"project_id": "xyz"}},
            "denied_servers": ["stripe"]
        }));
        assert!(both
            .check_tool_call("supabase", "execute_sql", &json!({"project_id": "autre"}))
            .is_err());
        assert!(both
            .check_tool_call("supabase", "execute_sql", &json!({"project_id": "xyz"}))
            .is_ok());
        assert!(both.check_tool_call("stripe", "list", &json!({})).is_err());
        // Le moteur annonce la cle : le client ne l'envoie qu'a un moteur qui la connait.
        assert!(
            tool_definition()["inputSchema"]["properties"]["policy"]["properties"]
                .get("refused_args")
                .is_some()
        );
    }

    #[test]
    fn policy_mal_formee_refusee() {
        for invalid in [
            json!(null),
            json!("supabase"),
            json!(["supabase"]),
            json!({"allowed_servers": "supabase"}),
            json!({"allowed_servers": [1]}),
            json!({"allowed_servers": [""]}),
            json!({"denied_servers": {"stripe": true}}),
            json!({"denied_servers": [null]}),
            json!({"pinned_args": ["supabase"]}),
            json!({"pinned_args": {"supabase": "xyz"}}),
            json!({"pinned_args": {"supabase": {"a": 1}, "Supa-base": {"a": 2}}}),
            json!({"allowed_server": ["supabase"]}),
            json!({"refused_args": ["supabase"]}),
            json!({"refused_args": {"supabase": {"argument": "a", "message": "m"}}}),
            json!({"refused_args": {"supabase": ["a"]}}),
            json!({"refused_args": {"supabase": [{"argument": "a"}]}}),
            json!({"refused_args": {"supabase": [{"argument": "-", "message": "m"}]}}),
            json!({"refused_args": {"supabase": [{"argument": "a", "message": " "}]}}),
            json!({"refused_args": {"supabase": [{"argument": "a", "message": "m", "tools": []}]}}),
            json!({"refused_args": {"supabase": [{"argument": "a", "message": "m", "tools": [1]}]}}),
            json!({"refused_args": {"supabase": [{"argument": "a", "message": "m", "tool": "x"}]}}),
            json!({"refused_args": {"supabase": [], "Supa-base": []}}),
        ] {
            assert!(
                RunPolicy::from_json(&invalid).is_err(),
                "{} doit etre refusee",
                invalid
            );
        }
    }

    #[test]
    fn policy_declaree_dans_le_schema_de_mcphub_run() {
        let def = tool_definition();
        let policy = &def["inputSchema"]["properties"]["policy"];
        assert_eq!(policy["type"], "object");
        assert_eq!(
            policy["description"],
            "Set by the McpHub client, not by the model."
        );
        assert_eq!(
            def["inputSchema"]["required"],
            json!(["code"]),
            "policy reste optionnelle"
        );
    }

    #[test]
    fn policy_enforced_seulement_si_appliquee() {
        let with = run_payload(2, 15, json!(["a"]), true, 4096);
        assert_eq!(
            with,
            json!({"calls": 2, "duration_ms": 15, "logs": ["a"], "policy": "enforced", "raw_child_bytes": 4096})
        );
        let without = run_payload(2, 15, json!([]), false, 0);
        assert!(without.get("policy").is_none());
        assert!(without.get("raw_child_bytes").is_none());
        assert_eq!(without, json!({"calls": 2, "duration_ms": 15, "logs": []}));
    }

    #[test]
    fn reglages() {
        assert!(parse(None).enabled);
        assert!(!parse(Some(&json!({"codeMode": false}))).enabled);
        let c = parse(Some(
            &json!({"codeMode": {"timeoutSecs": 1000, "maxCalls": 5}}),
        ));
        assert_eq!(c.timeout_secs, 300);
        assert_eq!(c.max_calls, 5);
    }

    #[tokio::test]
    async fn ligne_bornee() {
        let data = b"court\n".to_vec();
        let mut r = tokio::io::BufReader::new(&data[..]);
        assert_eq!(
            read_line_limited(&mut r, 10).await.unwrap().as_deref(),
            Some("court")
        );
        assert_eq!(read_line_limited(&mut r, 10).await.unwrap(), None);
        let big = [b'x'; 100];
        let mut r = tokio::io::BufReader::new(&big[..]);
        assert!(read_line_limited(&mut r, 10).await.is_err());
    }

    #[tokio::test]
    async fn quickjs_runs_async_logs_and_blocks_os_globals() {
        let mut proc = spawn_in_process_for_tests();
        let start = serde_json::json!({
            "t": "start",
            "timeout_secs": 5,
            "code": r#"
                console.log("hello", { ok: true });
                const hasProcess = typeof process !== "undefined";
                const hasRequire = typeof require !== "undefined";
                const hasFetch = typeof fetch !== "undefined";
                const sum = [1, 2, 3, 4].reduce((a, b) => a + b, 0);
                return { sum, hasProcess, hasRequire, hasFetch };
            "#
        })
        .to_string()
            + "\n";
        proc.stdin.write_all(start.as_bytes()).await.unwrap();
        proc.stdin.flush().await.unwrap();

        let mut reader = tokio::io::BufReader::new(proc.stdout.take().unwrap());
        let line = read_line_limited(&mut reader, MAX_LINE)
            .await
            .unwrap()
            .expect("done line");
        let msg: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["t"], "done", "{}", line);
        assert_eq!(
            msg["result"],
            json!({ "sum": 10, "hasProcess": false, "hasRequire": false, "hasFetch": false })
        );
        assert_eq!(msg["logs"], json!(["hello {\"ok\":true}"]));
    }

    #[tokio::test]
    async fn quickjs_supports_concurrent_promise_all_calls() {
        let mut proc = spawn_in_process_for_tests();
        let start = serde_json::json!({
            "t": "start",
            "timeout_secs": 5,
            "code": r#"
                const [a, b] = await Promise.all([
                    mcp.call("demo", "first", { n: 2 }),
                    mcp.call("demo", "second", { n: 5 }),
                ]);
                return a.value + b.value;
            "#
        })
        .to_string()
            + "\n";
        proc.stdin.write_all(start.as_bytes()).await.unwrap();
        proc.stdin.flush().await.unwrap();

        let mut reader = tokio::io::BufReader::new(proc.stdout.take().unwrap());
        let mut received = Vec::new();
        for _ in 0..2 {
            let line = read_line_limited(&mut reader, MAX_LINE)
                .await
                .unwrap()
                .expect("call line");
            received.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        // Reply in reverse order to verify concurrent resolution by id.
        for req in received.into_iter().rev() {
            assert_eq!(req["t"], "call");
            let id = req["id"].as_u64().unwrap();
            let n = req["args"]["n"].as_i64().unwrap();
            let reply =
                json!({ "id": id, "ok": true, "result": { "value": n * 10 } }).to_string() + "\n";
            proc.stdin.write_all(reply.as_bytes()).await.unwrap();
        }
        proc.stdin.flush().await.unwrap();

        let done_line = read_line_limited(&mut reader, MAX_LINE)
            .await
            .unwrap()
            .expect("done line");
        let done: Value = serde_json::from_str(&done_line).unwrap();
        assert_eq!(done["t"], "done", "{}", done_line);
        assert_eq!(done["result"], json!(70));
    }

    #[tokio::test]
    async fn quickjs_stops_infinite_loop_and_memory_bomb() {
        // CPU infinite loop must be interrupted at deadline.
        let mut proc = spawn_in_process_for_tests();
        let start = serde_json::json!({
            "t": "start",
            "timeout_secs": 1,
            "code": "while (true) {}"
        })
        .to_string()
            + "\n";
        proc.stdin.write_all(start.as_bytes()).await.unwrap();
        proc.stdin.flush().await.unwrap();
        let mut reader = tokio::io::BufReader::new(proc.stdout.take().unwrap());
        let line = read_line_limited(&mut reader, MAX_LINE)
            .await
            .unwrap()
            .expect("error line");
        let msg: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["t"], "error", "{}", line);
        assert!(
            msg["message"]
                .as_str()
                .unwrap_or_default()
                .contains("temps depasse"),
            "{}",
            line
        );

        // Memory bomb must fail under the 64 MB cap.
        let mut proc = spawn_in_process_for_tests();
        let start = serde_json::json!({
            "t": "start",
            "timeout_secs": 5,
            "code": "const a = []; for (let i = 0; i < 1000; i++) a.push('x'.repeat(1024 * 1024)); return a.length;"
        })
        .to_string()
            + "\n";
        proc.stdin.write_all(start.as_bytes()).await.unwrap();
        proc.stdin.flush().await.unwrap();
        let mut reader = tokio::io::BufReader::new(proc.stdout.take().unwrap());
        let line = read_line_limited(&mut reader, MAX_LINE)
            .await
            .unwrap()
            .expect("oom line");
        let msg: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(msg["t"], "error", "{}", line);
        let err = msg["message"].as_str().unwrap_or_default().to_lowercase();
        assert!(
            err.contains("memoire") || err.contains("memory"),
            "{}",
            line
        );
    }

    #[tokio::test]
    async fn quickjs_supports_proxy_syntax_and_guards_reserved_props() {
        let mut proc = spawn_in_process_for_tests();
        let start = serde_json::json!({
            "t": "start",
            "timeout_secs": 5,
            "code": r#"
                const nonThenable = (await Promise.resolve(mcp)) === mcp;
                const serverNonThenable = mcp.supabase.then === undefined;
                const jsonSafe = JSON.stringify(mcp) === "{}";
                const [a, b, c] = await Promise.all([
                    mcp.supabase.list_projects(),
                    mcp["cf-orchestrator"].deploy({ project: "demo" }),
                    mcp.call("github", "get_issue", { number: 7 }),
                ]);
                return { nonThenable, serverNonThenable, jsonSafe, a, b, c };
            "#
        })
        .to_string()
            + "\n";
        proc.stdin.write_all(start.as_bytes()).await.unwrap();
        proc.stdin.flush().await.unwrap();

        let mut reader = tokio::io::BufReader::new(proc.stdout.take().unwrap());
        let mut seen = Vec::new();
        for _ in 0..3 {
            let line = read_line_limited(&mut reader, MAX_LINE)
                .await
                .unwrap()
                .expect("call request");
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["t"], "call");
            seen.push((
                req["server"].as_str().unwrap().to_string(),
                req["tool"].as_str().unwrap().to_string(),
                req["args"].clone(),
            ));
            let reply = serde_json::json!({
                "id": req["id"],
                "ok": true,
                "result": { "echo": format!("{}/{}", req["server"].as_str().unwrap(), req["tool"].as_str().unwrap()) }
            })
            .to_string()
                + "\n";
            proc.stdin.write_all(reply.as_bytes()).await.unwrap();
            proc.stdin.flush().await.unwrap();
        }

        let done_line = read_line_limited(&mut reader, MAX_LINE)
            .await
            .unwrap()
            .expect("done");
        let done: Value = serde_json::from_str(&done_line).unwrap();
        assert_eq!(done["t"], "done", "{}", done_line);
        assert_eq!(done["result"]["nonThenable"], true);
        assert_eq!(done["result"]["serverNonThenable"], true);
        assert_eq!(done["result"]["jsonSafe"], true);
        assert_eq!(done["result"]["a"]["echo"], "supabase/list_projects");
        assert_eq!(done["result"]["b"]["echo"], "cf-orchestrator/deploy");
        assert_eq!(done["result"]["c"]["echo"], "github/get_issue");
        assert!(seen.iter().any(|(s, t, a)| s == "supabase" && t == "list_projects" && *a == json!({})));
        assert!(seen.iter().any(|(s, t, a)| s == "cf-orchestrator" && t == "deploy" && a["project"] == "demo"));
    }
}
