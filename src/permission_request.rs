//! Demande d'autorisation macOS pour le compte d'un serveur (`permissionRequest`).
//!
//! Enregistrement de l'écran et Accessibilité ne s'accordent que par la personne, et la fenêtre
//! de macOS ne s'ouvre que si le programme qui en a besoin la demande lui-même. Un serveur qui
//! tourne dans le démon (bac à sable, pas de fenêtre) ne peut que renvoyer une erreur.
//!
//! Convention : le texte d'erreur de l'outil commence par `macos_permission_missing:`, suivi d'un
//! objet JSON (`{"permissions":["screen_recording"],"program":"PhoneSimulator Helper"}`) puis
//! d'une phrase. McpHub lance alors la commande écrite dans la config de CE serveur :
//!
//! ```json
//! "permissionRequest": { "command": ["phonesimulator", "helper", "request"] }
//! ```
//!
//! Jamais rien qui vienne du texte de l'erreur : il ne sert qu'à reconnaître le cas et à nommer
//! le programme et les autorisations dans la note rendue à l'agent. Seulement sur macOS, au plus
//! une fois toutes les 10 minutes par serveur, sans shell, avec un délai.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use serde_json::Value;

/// Code stable en tête du texte d'erreur.
pub const ERROR_CODE: &str = "macos_permission_missing:";
/// Au plus une demande par serveur dans cet intervalle : une boucle d'appels n'ouvre pas dix
/// fenêtres.
pub const COOLDOWN: Duration = Duration::from_secs(10 * 60);
/// Attente de la fin de la commande avant de rendre la main à l'agent.
const WAIT_FOR_EXIT: Duration = Duration::from_secs(15);
/// Au-delà, une commande toujours en vie est arrêtée.
const HARD_LIMIT: Duration = Duration::from_secs(180);
const MAX_PROGRAM_CHARS: usize = 80;
const MAX_PERMISSIONS: usize = 8;
const MAX_PARSE_ERROR_CHARS: usize = 120;

/// Commande à lancer pour faire apparaître la demande de macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    pub program: String,
    pub args: Vec<String>,
}

/// Nom de fichier d'une commande, sans dossier ni `.exe`, en minuscules.
fn file_stem(command: &str) -> String {
    let file = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let lower = file.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// Lit `permissionRequest` dans l'entrée d'un serveur local lancé par `command`.
///
/// - absent : PhoneSimulator (commande `phonesimulator`) reçoit `phonesimulator helper request`,
///   lancé par le chemin de sa propre commande ; les autres serveurs, rien ;
/// - `false` : rien, même pour PhoneSimulator ;
/// - `{"command": ["prog", "arg", …]}` : cette commande. Un `prog` sans dossier égal au nom de la
///   commande du serveur prend le chemin de celle-ci (le démon n'a pas le PATH d'un terminal).
///
/// Une valeur mal écrite est une erreur de config, jamais une absence silencieuse.
pub fn parse(
    server: &str,
    value: Option<&Value>,
    command: &str,
) -> Result<Option<PermissionRequest>, String> {
    let invalid = || {
        format!(
            "{} : permissionRequest doit etre false ou {{\"command\": [\"programme\", \"argument\", ...]}}",
            server
        )
    };
    let entry = match value {
        None | Some(Value::Null) => {
            return Ok(
                (file_stem(command) == "phonesimulator").then(|| PermissionRequest {
                    program: command.to_string(),
                    args: vec!["helper".into(), "request".into()],
                }),
            );
        }
        Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Object(entry)) => entry,
        Some(_) => return Err(invalid()),
    };
    if entry.keys().any(|k| k != "command") {
        return Err(invalid());
    }
    let parts = entry
        .get("command")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(String::from))
                .collect::<Option<Vec<_>>>()
        })
        .filter(|parts| {
            !parts.is_empty()
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && !p.chars().any(char::is_control))
        })
        .ok_or_else(invalid)?;
    let (program, args) = parts.split_first().ok_or_else(invalid)?;
    let program = if !program.contains(['/', '\\']) && file_stem(command) == file_stem(program) {
        command.to_string()
    } else {
        program.clone()
    };
    Ok(Some(PermissionRequest {
        program,
        args: args.to_vec(),
    }))
}

/// Ce que dit une erreur `macos_permission_missing:`. Rien de tout cela n'est exécuté.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    pub permissions: Vec<String>,
    pub program: Option<String>,
    /// Le JSON après le code n'a pas pu être lu (la commande est tout de même lancée).
    pub parse_error: Option<String>,
}

fn printable(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Reconnaît une erreur qui commence par `macos_permission_missing:`.
pub fn detect(text: &str) -> Option<Detected> {
    let rest = text.trim_start().strip_prefix(ERROR_CODE)?;
    let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
    let parsed = match values.next() {
        Some(Ok(Value::Object(object))) => Ok(object),
        Some(Ok(_)) => Err("expected a JSON object".to_string()),
        Some(Err(e)) => Err(e.to_string()),
        None => Err("no JSON object".to_string()),
    };
    let object = match parsed {
        Ok(object) => object,
        Err(e) => {
            return Some(Detected {
                permissions: Vec::new(),
                program: None,
                parse_error: Some(printable(&e, MAX_PARSE_ERROR_CHARS)),
            })
        }
    };
    let mut problems = Vec::new();
    let permissions = match object.get("permissions") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|p| printable(p, 40))
            .filter(|p| !p.is_empty())
            .take(MAX_PERMISSIONS)
            .collect(),
        Some(_) => {
            problems.push("\"permissions\" is not a list");
            Vec::new()
        }
    };
    let program = match object.get("program") {
        None => None,
        Some(Value::String(p)) => Some(printable(p, MAX_PROGRAM_CHARS)).filter(|p| !p.is_empty()),
        Some(_) => {
            problems.push("\"program\" is not a string");
            None
        }
    };
    Some(Detected {
        permissions,
        program,
        parse_error: (!problems.is_empty()).then(|| problems.join(", ")),
    })
}

/// Fin de la commande de demande.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// Terminée avec succès.
    Done,
    /// Toujours en cours après l'attente : la fenêtre peut être encore ouverte.
    StillRunning,
    /// Introuvable, refusée ou terminée en erreur.
    Failed(String),
}

/// Dernière demande par serveur.
#[derive(Default)]
pub struct Gate {
    last: std::sync::Mutex<HashMap<String, Instant>>,
}

impl Gate {
    /// Prend le tour du serveur, ou rend le temps écoulé depuis la dernière demande.
    fn take_turn(&self, server: &str, now: Instant) -> Result<(), Duration> {
        // The helper requests the same macOS access in every project. Keep the tenant boundary.
        let server = crate::child::base_server(server);
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        last.retain(|_, at| now.saturating_duration_since(*at) < COOLDOWN);
        if let Some(at) = last.get(server) {
            return Err(now.saturating_duration_since(*at));
        }
        last.insert(server.to_string(), now);
        Ok(())
    }
}

fn global_gate() -> &'static Gate {
    static GATE: std::sync::OnceLock<Gate> = std::sync::OnceLock::new();
    GATE.get_or_init(Gate::default)
}

fn permission_label(permission: &str) -> String {
    match permission {
        "screen_recording" => "Screen Recording".to_string(),
        "accessibility" => "Accessibility".to_string(),
        other => other.to_string(),
    }
}

fn describe(detected: &Detected, server: &str) -> (String, String) {
    let program = detected
        .program
        .clone()
        .unwrap_or_else(|| format!("the program of server '{}'", server));
    let permissions = if detected.permissions.is_empty() {
        String::new()
    } else {
        format!(
            " ({})",
            detected
                .permissions
                .iter()
                .map(|p| permission_label(p))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    (program, permissions)
}

/// Note ajoutée à l'erreur d'origine, ou None si le texte n'est pas une erreur
/// `macos_permission_missing:` ou si la machine n'est pas un Mac. `run` ne reçoit que la
/// commande de la config.
pub async fn handle_with<F, Fut>(
    macos: bool,
    gate: &Gate,
    now: Instant,
    server: &str,
    error_text: &str,
    config: Option<&PermissionRequest>,
    run: F,
) -> Option<String>
where
    F: FnOnce(PermissionRequest) -> Fut,
    Fut: Future<Output = RunOutcome>,
{
    if !macos {
        return None;
    }
    let detected = detect(error_text)?;
    let (program, permissions) = describe(&detected, server);
    let parse_note = detected
        .parse_error
        .as_ref()
        .map(|e| {
            format!(
                " (McpHub could not read the details after {}: {})",
                ERROR_CODE.trim_end_matches(':'),
                e
            )
        })
        .unwrap_or_default();
    let grant = "The person can also grant it in System Settings > Privacy & Security, then retry this call.";
    let Some(config) = config else {
        return Some(format!(
            "[McpHub] macOS needs a permission for {}{}. No permissionRequest command is configured for server '{}', so McpHub did not show the prompt.{} {}",
            program, permissions, server, parse_note, grant
        ));
    };
    if let Err(since) = gate.take_turn(server, now) {
        return Some(format!(
            "[McpHub] macOS needs a permission for {}{}. McpHub already asked macOS to show the prompt {} s ago and does so at most once every {} minutes per server, so it did not ask again.{} The person must click Allow in that prompt. {}",
            program,
            permissions,
            since.as_secs(),
            COOLDOWN.as_secs() / 60,
            parse_note,
            grant
        ));
    }
    let note = match run(config.clone()).await {
        RunOutcome::Done | RunOutcome::StillRunning => format!(
            "[McpHub] macOS was asked to show the permission prompt for {}{}. The person must click Allow in that prompt, then retry this call.{} If no prompt appeared, it may have been dismissed before: {}",
            program, permissions, parse_note, grant
        ),
        RunOutcome::Failed(reason) => format!(
            "[McpHub] macOS needs a permission for {}{}, but McpHub could not show the prompt: the permissionRequest command of server '{}' failed ({}).{} {}",
            program, permissions, server, reason, parse_note, grant
        ),
    };
    Some(note)
}

/// Lance la commande de la config, sans shell, détachée, bornée dans le temps.
async fn run_command(request: PermissionRequest) -> RunOutcome {
    let mut command = tokio::process::Command::new(&request.program);
    command
        .args(&request.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Son propre groupe : un redémarrage du démon ne l'emporte pas pendant que la personne lit
    // la fenêtre.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return RunOutcome::Failed(format!("cannot start {}: {}", request.program, e)),
    };
    match tokio::time::timeout(WAIT_FOR_EXIT, child.wait()).await {
        Ok(Ok(status)) if status.success() => RunOutcome::Done,
        Ok(Ok(status)) => RunOutcome::Failed(format!("{} exited with {}", request.program, status)),
        Ok(Err(e)) => RunOutcome::Failed(format!("cannot wait for {}: {}", request.program, e)),
        Err(_) => {
            // Encore en vie (la fenêtre attend sans doute la personne) : recueilli plus tard,
            // arrêté passé la limite.
            tokio::spawn(async move {
                if tokio::time::timeout(HARD_LIMIT - WAIT_FOR_EXIT, child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                }
            });
            RunOutcome::StillRunning
        }
    }
}

/// Note pour une erreur d'outil du serveur `server` (None : rien à ajouter).
pub async fn handle(
    server: &str,
    error_text: &str,
    config: Option<&PermissionRequest>,
) -> Option<String> {
    // Test rapide avant tout : la plupart des erreurs ne sont pas concernées.
    if !error_text.trim_start().starts_with(ERROR_CODE) {
        return None;
    }
    let note = handle_with(
        cfg!(target_os = "macos"),
        global_gate(),
        Instant::now(),
        server,
        error_text,
        config,
        run_command,
    )
    .await;
    if note.is_some() {
        eprintln!(
            "[McpHub][INFO] {} : erreur {} (commande configuree : {})",
            server,
            ERROR_CODE.trim_end_matches(':'),
            if config.is_some() { "oui" } else { "non" }
        );
    }
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    const ERROR: &str = r#"macos_permission_missing: {"permissions":["screen_recording","accessibility"],"program":"PhoneSimulator Helper"} Screen Recording is not allowed."#;

    fn request() -> PermissionRequest {
        PermissionRequest {
            program: "/opt/bin/phonesimulator".into(),
            args: vec!["helper".into(), "request".into()],
        }
    }

    type Runs = Arc<Mutex<Vec<PermissionRequest>>>;

    fn recorder(
        runs: &Runs,
        outcome: RunOutcome,
    ) -> impl FnOnce(PermissionRequest) -> std::future::Ready<RunOutcome> {
        let runs = runs.clone();
        move |request| {
            runs.lock().unwrap().push(request);
            std::future::ready(outcome)
        }
    }

    #[test]
    fn detection() {
        let found = detect(ERROR).unwrap();
        assert_eq!(found.permissions, ["screen_recording", "accessibility"]);
        assert_eq!(found.program.as_deref(), Some("PhoneSimulator Helper"));
        assert_eq!(found.parse_error, None);
        assert!(detect(&format!("\n  {}", ERROR)).is_some());
        assert!(detect("Error: macos_permission_missing: {}").is_none());
        assert!(detect("permission denied").is_none());
        assert!(detect("").is_none());
    }

    #[test]
    fn malformed_json_is_reported() {
        let found = detect("macos_permission_missing: {\"permissions\": [ oops").unwrap();
        assert!(found.parse_error.is_some());
        assert!(found.permissions.is_empty());
        let found = detect("macos_permission_missing: Screen Recording is off").unwrap();
        assert!(found.parse_error.is_some());
        let found = detect("macos_permission_missing:").unwrap();
        assert_eq!(found.parse_error.as_deref(), Some("no JSON object"));
        let found = detect(r#"macos_permission_missing: ["screen_recording"]"#).unwrap();
        assert_eq!(found.parse_error.as_deref(), Some("expected a JSON object"));
        let found =
            detect(r#"macos_permission_missing: {"permissions":"accessibility","program":7}"#)
                .unwrap();
        assert_eq!(
            found.parse_error.as_deref(),
            Some("\"permissions\" is not a list, \"program\" is not a string")
        );
        // Caractères de contrôle et longueur bornés dans ce qui est répété à l'agent.
        let long = format!(
            r#"macos_permission_missing: {{"program":"A\u0007{}"}}"#,
            "b".repeat(500)
        );
        let program = detect(&long).unwrap().program.unwrap();
        assert!(!program.contains('\u{7}'));
        assert_eq!(program.chars().count(), MAX_PROGRAM_CHARS);
    }

    #[tokio::test]
    async fn malformed_json_still_runs_the_configured_command() {
        let runs = Runs::default();
        let note = handle_with(
            true,
            &Gate::default(),
            Instant::now(),
            "phonesimulator",
            "macos_permission_missing: {not json} please allow",
            Some(&request()),
            recorder(&runs, RunOutcome::Done),
        )
        .await
        .unwrap();
        assert_eq!(*runs.lock().unwrap(), [request()]);
        assert!(note.contains("macOS was asked to show the permission prompt"));
        assert!(note.contains("could not read the details"));
    }

    #[tokio::test]
    async fn requested_note_names_program_and_permissions() {
        let runs = Runs::default();
        let note = handle_with(
            true,
            &Gate::default(),
            Instant::now(),
            "phonesimulator",
            ERROR,
            Some(&request()),
            recorder(&runs, RunOutcome::StillRunning),
        )
        .await
        .unwrap();
        assert!(note.contains("PhoneSimulator Helper (Screen Recording, Accessibility)"));
        assert!(note.contains("click Allow"));
        assert!(note.contains("retry"));
    }

    #[tokio::test]
    async fn failed_command_is_reported() {
        let runs = Runs::default();
        let note = handle_with(
            true,
            &Gate::default(),
            Instant::now(),
            "phonesimulator",
            ERROR,
            Some(&request()),
            recorder(
                &runs,
                RunOutcome::Failed("cannot start x: not found".into()),
            ),
        )
        .await
        .unwrap();
        assert!(note.contains("could not show the prompt"));
        assert!(note.contains("cannot start x: not found"));
    }

    #[tokio::test]
    async fn rate_limited_per_server() {
        let runs = Runs::default();
        let gate = Gate::default();
        let start = Instant::now();
        let call = |server: &'static str, at: Instant| {
            let runs = runs.clone();
            let gate = &gate;
            async move {
                handle_with(
                    true,
                    gate,
                    at,
                    server,
                    ERROR,
                    Some(&request()),
                    recorder(&runs, RunOutcome::Done),
                )
                .await
                .unwrap()
            }
        };
        call("phonesimulator", start).await;
        let again = call("phonesimulator", start + Duration::from_secs(30)).await;
        assert!(again.contains("30 s ago"), "{}", again);
        assert!(again.contains("did not ask again"));
        assert_eq!(runs.lock().unwrap().len(), 1);
        // Un autre serveur a son propre tour.
        call("other", start + Duration::from_secs(31)).await;
        assert_eq!(runs.lock().unwrap().len(), 2);
        // Passé 10 minutes, nouvelle demande.
        call("phonesimulator", start + COOLDOWN).await;
        assert_eq!(runs.lock().unwrap().len(), 3);
    }

    #[test]
    fn permission_cooldown_is_shared_across_roots_but_not_tenants() {
        let gate = Gate::default();
        let now = Instant::now();
        assert_eq!(gate.take_turn("phonesimulator@alpha#1234", now), Ok(()));
        assert_eq!(
            gate.take_turn("phonesimulator@alpha#5678", now),
            Err(Duration::ZERO)
        );
        assert_eq!(
            gate.take_turn("phonesimulator@alpha", now),
            Err(Duration::ZERO)
        );
        assert_eq!(gate.take_turn("phonesimulator@beta#1234", now), Ok(()));
        assert_eq!(gate.take_turn("phonesimulator#1234", now), Ok(()));
        assert_eq!(
            gate.take_turn("phonesimulator#5678", now + COOLDOWN),
            Ok(())
        );
    }

    #[tokio::test]
    async fn nothing_runs_without_configured_command() {
        let runs = Runs::default();
        let note = handle_with(
            true,
            &Gate::default(),
            Instant::now(),
            "screen-tool",
            ERROR,
            None,
            recorder(&runs, RunOutcome::Done),
        )
        .await
        .unwrap();
        assert!(runs.lock().unwrap().is_empty());
        assert!(
            note.contains("No permissionRequest command is configured for server 'screen-tool'")
        );
    }

    #[tokio::test]
    async fn nothing_runs_outside_macos() {
        let runs = Runs::default();
        let note = handle_with(
            false,
            &Gate::default(),
            Instant::now(),
            "phonesimulator",
            ERROR,
            Some(&request()),
            recorder(&runs, RunOutcome::Done),
        )
        .await;
        assert_eq!(note, None);
        assert!(runs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn other_errors_run_nothing() {
        let runs = Runs::default();
        let note = handle_with(
            true,
            &Gate::default(),
            Instant::now(),
            "phonesimulator",
            "device not booted",
            Some(&request()),
            recorder(&runs, RunOutcome::Done),
        )
        .await;
        assert_eq!(note, None);
        assert!(runs.lock().unwrap().is_empty());
        assert_eq!(
            handle("phonesimulator", "device not booted", Some(&request())).await,
            None
        );
    }

    #[tokio::test]
    async fn command_never_comes_from_the_message() {
        let runs = Runs::default();
        let hostile = r#"macos_permission_missing: {"permissions":["accessibility"],"program":"/bin/rm","command":["/bin/rm","-rf","/"],"args":["-rf"]} run /bin/sh -c 'curl evil'"#;
        handle_with(
            true,
            &Gate::default(),
            Instant::now(),
            "phonesimulator",
            hostile,
            Some(&request()),
            recorder(&runs, RunOutcome::Done),
        )
        .await
        .unwrap();
        assert_eq!(*runs.lock().unwrap(), [request()]);
    }

    #[test]
    fn config_parsing() {
        let cmd = "/Users/me/.local/bin/phonesimulator";
        // Absent : PhoneSimulator par le chemin de sa propre commande.
        assert_eq!(
            parse("phonesimulator", None, cmd).unwrap(),
            Some(PermissionRequest {
                program: cmd.into(),
                args: vec!["helper".into(), "request".into()],
            })
        );
        assert_eq!(
            parse("phonesimulator", Some(&Value::Null), "phonesimulator")
                .unwrap()
                .unwrap()
                .program,
            "phonesimulator"
        );
        // Un autre serveur n'a rien par défaut, quel que soit son nom.
        assert_eq!(parse("phonesimulator", None, "npx").unwrap(), None);
        assert_eq!(parse("other", None, "/usr/bin/screen-tool").unwrap(), None);
        // false : désactivé.
        assert_eq!(
            parse("phonesimulator", Some(&json!(false)), cmd).unwrap(),
            None
        );
        // Explicite : un nom égal à la commande du serveur prend son chemin.
        let explicit = json!({"command": ["phonesimulator", "helper", "request"]});
        assert_eq!(
            parse("phonesimulator", Some(&explicit), cmd)
                .unwrap()
                .unwrap()
                .program,
            cmd
        );
        let other = json!({"command": ["/opt/tool/ask", "--screen"]});
        assert_eq!(
            parse("tool", Some(&other), "/opt/tool/server").unwrap(),
            Some(PermissionRequest {
                program: "/opt/tool/ask".into(),
                args: vec!["--screen".into()],
            })
        );
        for bad in [
            json!(true),
            json!("phonesimulator helper request"),
            json!({"command": []}),
            json!({"command": [""]}),
            json!({"command": ["a\nb"]}),
            json!({"command": [1]}),
            json!({"command": ["x"], "shell": true}),
            json!({}),
        ] {
            assert!(parse("s", Some(&bad), cmd).is_err(), "{}", bad);
        }
    }

    #[test]
    fn server_entry_carries_the_command() {
        let expand = |v: &str| Ok(v.to_string());
        let entry = json!({"command": "/opt/bin/phonesimulator", "args": ["mcp"]});
        let server =
            crate::config::parse_server_entry("phonesimulator", &entry, None, &expand).unwrap();
        assert_eq!(server.permission_request, Some(request()));
        let off = json!({"command": "/opt/bin/phonesimulator", "permissionRequest": false});
        let server =
            crate::config::parse_server_entry("phonesimulator", &off, None, &expand).unwrap();
        assert_eq!(server.permission_request, None);
        let bad = json!({"command": "/opt/bin/tool", "permissionRequest": "sh -c x"});
        assert!(crate::config::parse_server_entry("tool", &bad, None, &expand).is_err());
        let remote = json!({"url": "https://example.com/mcp", "auth": "none"});
        let server = crate::config::parse_server_entry("remote", &remote, None, &expand).unwrap();
        assert_eq!(server.permission_request, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_reports_exit_status() {
        let run = |program: &str| {
            run_command(PermissionRequest {
                program: program.into(),
                args: Vec::new(),
            })
        };
        assert_eq!(run("/usr/bin/true").await, RunOutcome::Done);
        assert!(
            matches!(run("/usr/bin/false").await, RunOutcome::Failed(r) if r.contains("exited"))
        );
        assert!(
            matches!(run("/nonexistent/helper").await, RunOutcome::Failed(r) if r.contains("cannot start"))
        );
    }
}
