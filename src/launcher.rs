//! Lanceur d'applications pour les serveurs isolés.
//!
//! Le bac à sable interdit `/usr/bin/open` : il permet de sortir de l'isolement. La seule issue
//! était `allowExec: ["open"]`, qui rend au serveur le droit d'ouvrir n'importe quelle application
//! ou adresse (le bac à sable de macOS ne filtre pas les arguments d'un programme).
//!
//! Ici c'est McpHub, hors bac à sable, qui ouvre l'application pour le compte du serveur, d'après
//! une liste fermée écrite par l'utilisateur dans la config de ce serveur :
//!
//! ```json
//! "launch": {
//!   "browser": {
//!     "app": "Google Chrome",
//!     "args": ["--profile-directory=*", "--user-data-dir=~/Library/Application Support/MyTool/*"],
//!     "urls": ["http://127.0.0.1:*"]
//!   }
//! }
//! ```
//!
//! Le serveur demande `com.soflution.mcphub/launch` avec `{"app": "browser", "args": [...], "url":
//! "..."}`. Il ne choisit que parmi ce qui est écrit : l'application par son identifiant, chaque
//! argument contre un motif, l'adresse contre une origine. Tout le reste est refusé, et chaque
//! demande (acceptée ou non) va au journal d'audit.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Requête d'un serveur local à McpHub : ouvrir une application de sa liste `launch`.
pub const LAUNCH_METHOD: &str = "com.soflution.mcphub/launch";

const MAX_ARGS: usize = 32;
const MAX_ARG_CHARS: usize = 4096;
/// Un motif d'argument commence par une partie fixe d'au moins cette longueur : `*`, `-*` et
/// `--*` laisseraient passer n'importe quelle option de l'application.
const MIN_FIXED_PREFIX: usize = 3;
/// Lancements par serveur et par minute : un serveur détraqué n'ouvre pas cent fenêtres.
const MAX_LAUNCHES_PER_MINUTE: usize = 10;

/// Origine autorisée pour l'adresse à ouvrir : schéma et hôte exacts, port exact ou libre.
#[derive(Debug, Clone, PartialEq)]
pub struct UrlPattern {
    scheme: String,
    host: String,
    /// None = n'importe quel port (`http://127.0.0.1:*`).
    port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaunchEntry {
    /// macOS : nom ou chemin de l'application (`open -a`). Ailleurs : chemin du programme.
    pub app: String,
    /// Motifs des arguments acceptés (`*` = une suite quelconque de caractères).
    pub args: Vec<String>,
    pub urls: Vec<UrlPattern>,
}

/// La liste `launch` d'un serveur, par identifiant.
pub type LaunchConfig = BTreeMap<String, LaunchEntry>;

fn clean(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(char::is_control)
}

fn string_list(label: &str, value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(String::from))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| format!("{} doit etre une liste de chaines", label))
}

fn parse_url_pattern(label: &str, pattern: &str) -> Result<UrlPattern, String> {
    let (origin, any_port) = match pattern.strip_suffix(":*") {
        Some(origin) => (origin, true),
        None => (pattern, false),
    };
    let invalid = || {
        format!(
            "{} : \"{}\" doit etre une origine http ou https, comme http://127.0.0.1:* ou https://example.com",
            label, pattern
        )
    };
    let url = reqwest::Url::parse(origin).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(invalid)?;
    // Hôte exact : `*` n'y est pas un joker, l'accepter laisserait croire le contraire.
    let plain = matches!(url.scheme(), "http" | "https")
        && !host.contains('*')
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        // `:*` remplace le port : `http://hote:80:*` n'a pas de sens (et `url.port()` tait le port
        // par défaut du schéma, d'où la comparaison au texte).
        && (!any_port || origin == format!("{}://{}", url.scheme(), host));
    if !plain {
        return Err(invalid());
    }
    Ok(UrlPattern {
        scheme: url.scheme().to_string(),
        host: host.to_string(),
        port: if any_port {
            None
        } else {
            url.port_or_known_default()
        },
    })
}

/// Lit `launch` dans l'entrée d'un serveur. Une liste mal écrite est une erreur de config, jamais
/// une liste vide en silence : l'utilisateur croirait son application autorisée.
pub fn parse(server: &str, value: Option<&Value>, home: &str) -> Result<LaunchConfig, String> {
    parse_for(cfg!(target_os = "macos"), server, value, home)
}

/// `macos` : `app` peut être le nom d'une application (`open -a` la trouve) ; ailleurs, c'est le
/// chemin absolu d'un programme, lancé tel quel.
fn parse_for(
    macos: bool,
    server: &str,
    value: Option<&Value>,
    home: &str,
) -> Result<LaunchConfig, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(LaunchConfig::new());
    };
    let entries = value
        .as_object()
        .ok_or_else(|| format!("{} : launch doit etre un objet", server))?;
    let mut config = LaunchConfig::new();
    for (id, entry) in entries {
        let label = format!("{} : launch.{}", server, id);
        let valid_id = !id.is_empty()
            && id.len() <= 40
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
        if !valid_id {
            return Err(format!(
                "{} : identifiant invalide (lettres, chiffres, _ . -)",
                label
            ));
        }
        let app = entry
            .get("app")
            .and_then(Value::as_str)
            .map(|app| match app.strip_prefix("~/") {
                Some(rest) => format!("{}/{}", home, rest),
                None => app.to_string(),
            })
            .filter(|app| clean(app) && !app.starts_with('-'))
            .ok_or_else(|| format!("{}.app manquant ou invalide", label))?;
        if !macos && !std::path::Path::new(&app).is_absolute() {
            return Err(format!(
                "{}.app doit etre le chemin absolu du programme sur ce systeme",
                label
            ));
        }
        let mut args = Vec::new();
        for pattern in string_list(&format!("{}.args", label), entry.get("args"))? {
            let fixed = pattern.split('*').next().unwrap_or("");
            if !clean(&pattern)
                || !pattern.starts_with('-')
                || fixed.chars().count() < MIN_FIXED_PREFIX
            {
                return Err(format!(
                    "{}.args : \"{}\" doit etre une option (commencer par -) avec au moins {} caracteres fixes avant *",
                    label, pattern, MIN_FIXED_PREFIX
                ));
            }
            args.push(pattern.replace("=~/", &format!("={}/", home)));
        }
        let urls = string_list(&format!("{}.urls", label), entry.get("urls"))?
            .iter()
            .map(|pattern| parse_url_pattern(&format!("{}.urls", label), pattern))
            .collect::<Result<Vec<_>, _>>()?;
        config.insert(id.clone(), LaunchEntry { app, args, urls });
    }
    Ok(config)
}

/// `*` vaut une suite quelconque de caractères (vide comprise) ; tout le reste est littéral.
fn glob_match(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Une demande acceptée : ce qui sera lancé, exactement.
#[derive(Debug, Clone, PartialEq)]
pub struct Launch {
    pub app: String,
    pub args: Vec<String>,
    pub url: Option<String>,
}

fn check_url(entry: &LaunchEntry, raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw).map_err(|_| "url is not a valid URL".to_string())?;
    let allowed = url.username().is_empty()
        && url.password().is_none()
        && entry.urls.iter().any(|pattern| {
            url.scheme() == pattern.scheme
                && url.host_str() == Some(pattern.host.as_str())
                && pattern
                    .port
                    .is_none_or(|port| url.port_or_known_default() == Some(port))
        });
    if !allowed {
        return Err(
            "url is outside the origins this app may open (launch.<id>.urls in the server's McpHub config)"
                .into(),
        );
    }
    // La forme normalisée : jamais une chaîne que `open` lirait comme une option.
    Ok(url.to_string())
}

/// Confronte une demande à la liste du serveur. Rien n'est deviné ni corrigé : un argument hors
/// motif refuse toute la demande.
pub fn decide(config: &LaunchConfig, params: &Value) -> Result<Launch, String> {
    let id = params
        .get("app")
        .and_then(Value::as_str)
        .ok_or("params.app (the id of an app of this server's launch list) is required")?;
    let entry = config.get(id).ok_or_else(|| {
        if config.is_empty() {
            "this server has no launch list: add \"launch\": {\"<id>\": {\"app\": \"...\"}} to its entry in the McpHub config".to_string()
        } else {
            format!(
                "\"{}\" is not in this server's launch list ({})",
                id.chars().take(40).collect::<String>(),
                config.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        }
    })?;
    let args = match params.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => string_list("params.args", Some(value))
            .map_err(|_| "params.args must be a list of strings".to_string())?,
    };
    if args.len() > MAX_ARGS {
        return Err(format!("too many arguments (at most {})", MAX_ARGS));
    }
    for arg in &args {
        let safe = clean(arg)
            && arg.chars().count() <= MAX_ARG_CHARS
            // Un motif de dossier (`--user-data-dir=/a/b/*`) ne doit pas mener ailleurs par `..`.
            && !arg.split(['/', '\\', '=']).any(|part| part == "..");
        if !safe || !entry.args.iter().any(|pattern| glob_match(pattern, arg)) {
            return Err(format!(
                "argument \"{}\" is not allowed for \"{}\" (launch.{}.args in the server's McpHub config)",
                arg.chars().take(80).collect::<String>(),
                id,
                id
            ));
        }
    }
    let url = match params.get("url") {
        None | Some(Value::Null) => None,
        Some(value) => Some(check_url(
            entry,
            value.as_str().ok_or("params.url must be a string")?,
        )?),
    };
    Ok(Launch {
        app: entry.app.clone(),
        args,
        url,
    })
}

/// Le programme et ses arguments, sans shell. macOS : `open -g` (arrière-plan, jamais devant
/// l'utilisateur), `-n` quand il y a des arguments (une application déjà ouverte les ignorerait).
/// Ailleurs : le programme déclaré, directement.
pub fn command_line(macos: bool, launch: &Launch) -> (String, Vec<String>) {
    if !macos {
        let mut argv = launch.args.clone();
        argv.extend(launch.url.clone());
        return (launch.app.clone(), argv);
    }
    let mut argv = vec!["-g".to_string()];
    if !launch.args.is_empty() {
        argv.push("-n".into());
    }
    argv.push("-a".into());
    argv.push(launch.app.clone());
    argv.extend(launch.url.clone());
    if !launch.args.is_empty() {
        argv.push("--args".into());
        argv.extend(launch.args.iter().cloned());
    }
    ("/usr/bin/open".to_string(), argv)
}

#[cfg(test)]
pub static TEST_LAUNCHES: std::sync::Mutex<Vec<(String, Vec<String>)>> =
    std::sync::Mutex::new(Vec::new());

/// En test, rien n'est lancé : la ligne de commande est notée.
#[cfg(test)]
async fn execute(launch: &Launch) -> Result<(), String> {
    TEST_LAUNCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(command_line(true, launch));
    Ok(())
}

#[cfg(not(test))]
async fn execute(launch: &Launch) -> Result<(), String> {
    let macos = cfg!(target_os = "macos");
    let (program, argv) = command_line(macos, launch);
    let mut command = tokio::process::Command::new(&program);
    command
        .args(&argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if macos {
        // `open` rend la main dès que l'application est lancée ; son code dit si elle existe.
        let status = tokio::time::timeout(Duration::from_secs(20), command.status())
            .await
            .map_err(|_| "open did not answer in 20 s".to_string())?
            .map_err(|e| format!("cannot run {}: {}", program, e))?;
        return if status.success() {
            Ok(())
        } else {
            Err(format!(
                "open could not start \"{}\" ({})",
                launch.app, status
            ))
        };
    }
    // L'application vit sa vie : son propre groupe (elle survit au redémarrage du démon), et une
    // tâche qui recueille sa fin pour ne pas laisser de processus zombie.
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0000_0008 | 0x0000_0200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {}: {}", program, e))?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(test)]
fn record(_entry: crate::audit::AuditEntry) {}

#[cfg(not(test))]
fn record(entry: crate::audit::AuditEntry) {
    let config = match crate::config::load_dedicated() {
        crate::config::Dedicated::Valid(config) => config.audit,
        _ => crate::audit::AuditConfig::default(),
    };
    crate::audit::AuditLogger::new(crate::audit::default_path()).record(&config, entry);
}

/// La liste d'un serveur en marche et son compteur de lancements.
pub struct Launcher {
    config: LaunchConfig,
    recent: std::sync::Mutex<VecDeque<Instant>>,
}

impl Launcher {
    pub fn new(config: LaunchConfig) -> Self {
        Self {
            config,
            recent: std::sync::Mutex::new(VecDeque::new()),
        }
    }

    fn within_limit(&self, now: Instant) -> bool {
        let mut recent = self
            .recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            recent.pop_front();
        }
        if recent.len() >= MAX_LAUNCHES_PER_MINUTE {
            return false;
        }
        recent.push_back(now);
        true
    }

    /// Traite `com.soflution.mcphub/launch` : la réponse JSON-RPC (`result`, ou code et message
    /// d'erreur), et une ligne au journal d'audit dans tous les cas.
    pub async fn handle(&self, server: &str, params: &Value) -> Result<Value, (i64, String)> {
        let decision = decide(&self.config, params)
            .map_err(|reason| (-32602, reason))
            .and_then(|launch| {
                if self.within_limit(Instant::now()) {
                    Ok(launch)
                } else {
                    Err((
                        -32000,
                        format!(
                            "too many launches (at most {} per minute for one server)",
                            MAX_LAUNCHES_PER_MINUTE
                        ),
                    ))
                }
            });
        let asked = params
            .get("app")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .chars()
            .take(40)
            .collect::<String>();
        let mut entry = crate::audit::AuditEntry {
            server: server.to_string(),
            tool: format!("launch:{}", asked),
            mode: "launch",
            policy: "launch".into(),
            arguments: Some(serde_json::json!({
                "args": params.get("args").cloned().unwrap_or(Value::Null),
                "url": params.get("url").cloned().unwrap_or(Value::Null),
            })),
            tenant: server.split_once('@').map(|(_, tenant)| tenant.to_string()),
            ..Default::default()
        };
        let outcome = match decision {
            Err((code, reason)) => {
                entry.decision = "deny";
                entry.status = "blocked";
                entry.error = Some(reason.clone());
                eprintln!("[McpHub][LAUNCH] {} : refuse ({})", server, reason);
                Err((code, reason))
            }
            Ok(launch) => {
                entry.decision = "allow";
                match execute(&launch).await {
                    Ok(()) => {
                        entry.status = "ok";
                        eprintln!("[McpHub][LAUNCH] {} : {} lance", server, launch.app);
                        Ok(serde_json::json!({ "launched": true }))
                    }
                    Err(error) => {
                        entry.status = "error";
                        entry.error = Some(error.clone());
                        eprintln!("[McpHub][LAUNCH] {} : echec ({})", server, error);
                        Err((-32000, error))
                    }
                }
            }
        };
        record(entry);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config() -> LaunchConfig {
        parse_for(
            true,
            "srv",
            Some(&json!({
                "browser": {
                    "app": "Google Chrome",
                    "args": ["--profile-directory=*", "--user-data-dir=~/Library/Application Support/MyTool/*", "--incognito"],
                    "urls": ["http://127.0.0.1:*", "https://example.com"]
                },
                "notes": { "app": "/Applications/Notes.app" }
            })),
            "/Users/me",
        )
        .expect("config valide")
    }

    #[test]
    fn motifs() {
        assert!(glob_match(
            "--profile-directory=*",
            "--profile-directory=Profile 2"
        ));
        assert!(glob_match("--profile-directory=*", "--profile-directory="));
        assert!(!glob_match("--profile-directory=*", "--profile-dir=x"));
        assert!(glob_match("--incognito", "--incognito"));
        assert!(!glob_match("--incognito", "--incognito=1"));
        assert!(glob_match("--a=*/b/*.txt", "--a=x/b/y.txt"));
        assert!(!glob_match("--a=*/b/*.txt", "--a=x/c/y.txt"));
        assert!(!glob_match("--a=*z", "--a=zy"));
    }

    #[test]
    fn demande_acceptee() {
        let launch = decide(
            &config(),
            &json!({
                "app": "browser",
                "args": ["--user-data-dir=/Users/me/Library/Application Support/MyTool/p1", "--profile-directory=Default"],
                "url": "http://127.0.0.1:9222/json"
            }),
        )
        .expect("acceptée");
        assert_eq!(launch.app, "Google Chrome");
        assert_eq!(
            command_line(true, &launch),
            (
                "/usr/bin/open".to_string(),
                vec![
                    "-g",
                    "-n",
                    "-a",
                    "Google Chrome",
                    "http://127.0.0.1:9222/json",
                    "--args",
                    "--user-data-dir=/Users/me/Library/Application Support/MyTool/p1",
                    "--profile-directory=Default"
                ]
                .into_iter()
                .map(String::from)
                .collect()
            )
        );
        // Sans argument : pas de nouvelle instance, toujours en arrière-plan.
        let plain = decide(&config(), &json!({"app": "notes"})).expect("acceptée");
        assert_eq!(
            command_line(true, &plain).1,
            vec!["-g", "-a", "/Applications/Notes.app"]
        );
        // Hors macOS : le programme déclaré, ses arguments puis l'adresse.
        assert_eq!(
            command_line(false, &launch),
            (
                "Google Chrome".to_string(),
                vec![
                    "--user-data-dir=/Users/me/Library/Application Support/MyTool/p1".to_string(),
                    "--profile-directory=Default".to_string(),
                    "http://127.0.0.1:9222/json".to_string()
                ]
            )
        );
    }

    #[test]
    fn demandes_refusees() {
        let config = config();
        let refused = |params: Value| decide(&config, &params).expect_err("refus attendu");
        assert!(refused(json!({})).contains("params.app"));
        assert!(refused(json!({"app": "safari"})).contains("browser, notes"));
        // Option absente de la liste, y compris celle qui ouvrirait le navigateur au pilotage.
        for arg in [
            "--remote-debugging-port=9222",
            "--profile-directory",
            "-n",
            "--user-data-dir=/Users/me/Library/Application Support/Google/Chrome",
            "--user-data-dir=/Users/me/Library/Application Support/MyTool/../Google/Chrome",
            "--profile-directory=a\nb",
        ] {
            let reason = refused(json!({"app": "browser", "args": [arg]}));
            assert!(reason.contains("not allowed"), "{} : {}", arg, reason);
        }
        // Une application sans motif n'accepte aucun argument.
        assert!(refused(json!({"app": "notes", "args": ["--x=1"]})).contains("not allowed"));
        assert!(refused(json!({"app": "browser", "args": "--incognito"})).contains("list"));
        // Adresses : autre hôte, autre schéma, port imposé, identifiants, option déguisée.
        for url in [
            "http://127.0.0.1.evil.example/",
            "http://127.0.0.1:1@evil.example/",
            "http://user@127.0.0.1:9222/",
            "https://127.0.0.1:9222/",
            "https://example.com:8443/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "--args",
        ] {
            let reason = refused(json!({"app": "browser", "url": url}));
            assert!(reason.contains("url"), "{} : {}", url, reason);
        }
        assert!(refused(json!({"app": "notes", "url": "https://example.com"})).contains("url"));
        assert!(decide(
            &config,
            &json!({"app": "browser", "url": "https://example.com/a?b=c"})
        )
        .is_ok());
        // Sans liste du tout : le message dit quoi écrire.
        let none = decide(&LaunchConfig::new(), &json!({"app": "browser"})).unwrap_err();
        assert!(none.contains("no launch list"), "{}", none);
    }

    #[test]
    fn config_invalide_refusee() {
        let bad =
            |value: Value| parse_for(true, "srv", Some(&value), "/Users/me").expect_err("refus");
        assert!(bad(json!(["Google Chrome"])).contains("objet"));
        assert!(bad(json!({"a b": {"app": "X"}})).contains("identifiant"));
        assert!(bad(json!({"a": {}})).contains("app"));
        assert!(bad(json!({"a": {"app": "-n"}})).contains("app"));
        for pattern in ["*", "-*", "--*", "profile=*", "--\n"] {
            let error = bad(json!({"a": {"app": "X", "args": [pattern]}}));
            assert!(error.contains("args"), "{} : {}", pattern, error);
        }
        for pattern in [
            "*",
            "file:///tmp",
            "http://*",
            "http://127.0.0.1/path",
            "http://u@127.0.0.1",
            "http://127.0.0.1:80:*",
        ] {
            let error = bad(json!({"a": {"app": "X", "urls": [pattern]}}));
            assert!(error.contains("urls"), "{} : {}", pattern, error);
        }
        assert!(bad(json!({"a": {"app": "X", "args": "--x=*"}})).contains("liste"));
        assert_eq!(parse("srv", None, "/Users/me"), Ok(LaunchConfig::new()));
        // Hors macOS : un nom d'application ne désigne rien, il faut le chemin du programme.
        let by_name = json!({"a": {"app": "Google Chrome"}});
        let error = parse_for(false, "srv", Some(&by_name), "/home/me").expect_err("refus");
        assert!(error.contains("chemin absolu"), "{}", error);
        let program = std::env::current_exe().expect("programme du test");
        let by_path = json!({"a": {"app": program.to_string_lossy()}});
        assert!(parse_for(false, "srv", Some(&by_path), "/home/me").is_ok());
        // `~` développé dans le chemin de l'application et dans les motifs.
        let config = config();
        assert_eq!(
            config["browser"].args[1],
            "--user-data-dir=/Users/me/Library/Application Support/MyTool/*"
        );
    }

    #[tokio::test]
    async fn lancements_bornes_et_reponses() {
        let launcher = Launcher::new(config());
        let refused = launcher
            .handle("srv", &json!({"app": "browser", "args": ["--no-sandbox"]}))
            .await
            .expect_err("refus");
        assert_eq!(refused.0, -32602);
        for _ in 0..MAX_LAUNCHES_PER_MINUTE {
            let ok = launcher.handle("srv", &json!({"app": "notes"})).await;
            assert_eq!(ok, Ok(json!({"launched": true})));
        }
        let limited = launcher
            .handle("srv", &json!({"app": "notes"}))
            .await
            .expect_err("limite");
        assert_eq!(limited.0, -32000);
        assert!(limited.1.contains("too many launches"), "{}", limited.1);
    }
}
