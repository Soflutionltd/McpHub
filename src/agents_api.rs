//! Routes `/api/agents/*` du tableau de bord : skills, règles et plugins des agents, et
//! réglages imposés aux clients.
//!
//! Les lectures (`status`, `item`, `profiles`) ne font que lire des fichiers et tournent dans
//! le démon.
//!
//! Les écritures lancent `git` et `claude`, et une passe de mise à jour modifie son
//! environnement : aucune ne tourne dans un fil du démon. Chacune est un processus enfant du
//! même binaire (`McpHub agents <commande> --json`), limité en durée, dont la sortie JSON est
//! rendue telle quelle. Une seule à la fois : une deuxième reçoit 409.
//!
//! La synchronisation de fond (`auto_sync_loop`) passe par le même processus enfant et prend
//! la même place : elle remplace celle que MemoryPilot lançait à chaque début de session, et
//! ne tourne que sur le dossier du hub. La même passe applique les « project skills »
//! (`agents.projectSkills`) aux projets connus.
//!
//! Ce module valide ce qui vient de la page avant de le passer à la commande. La ligne de
//! commande accepte un chemin local ou une adresse SSH pour un dépôt ; la page, seulement
//! `owner/repo`, `owner/repo@skill` ou une adresse https. Elle branche ou débranche plusieurs
//! outils d'un coup ; la page, un seul outil connu à la fois.

use mcp_hub::agents::enforced_codex::Setting;
use mcp_hub::agents::{auto_update, enforced, layout, manage, profiles, sync};
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::Duration;

const SYNC_LIMIT: Duration = Duration::from_secs(180);
/// Une vérification clone chaque dépôt suivi, l'un après l'autre.
const CHECK_LIMIT: Duration = Duration::from_secs(600);
const STAGE_LIMIT: Duration = Duration::from_secs(330);
const APPLY_LIMIT: Duration = Duration::from_secs(180);
const MAX_REPO_CHARS: usize = 300;
const MAX_REPO_PATH_CHARS: usize = 200;
const MAX_BRANCH_CHARS: usize = 100;
/// Longueur maximale d'une règle reçue de la page.
const MAX_RULE_CHARS: usize = 300;
/// Fin de la sortie d'erreur d'une commande, jointe à une réponse quand elle n'a rien rendu
/// de lisible.
const STDERR_SHOWN_CHARS: usize = 600;

/// Une réponse HTTP : son code et son corps JSON.
#[derive(Debug, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    fn ok(body: Value) -> Reply {
        Reply { status: 200, body }
    }

    fn error(status: u16, code: &str, message: impl Into<String>) -> Reply {
        Reply {
            status,
            body: json!({"error": message.into(), "code": code}),
        }
    }

    fn invalid(message: impl Into<String>) -> Reply {
        Reply::error(400, "invalid", message)
    }

    /// Le message d'erreur d'un refus, pour le journal d'audit.
    pub fn failure(&self) -> Option<String> {
        (self.status >= 400).then(|| {
            self.body["error"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| format!("HTTP {}", self.status))
        })
    }
}

// ─── Lectures ────────────────────────────────────────────────────────────

/// `GET /api/agents/status`.
pub fn status() -> Reply {
    match manage::status() {
        Ok(status) => Reply::ok(status),
        Err(error) => Reply::error(500, "failed", error),
    }
}

/// `GET /api/agents/item?type=skill|rule|plugin&name=...[&file=...]`.
pub fn item(kind: Option<String>, name: Option<String>, file: Option<String>) -> Reply {
    let (Some(kind), Some(name)) = (kind, name) else {
        return Reply::invalid("type and name are required");
    };
    let found = match manage::item(&kind, &name, file.as_deref()) {
        // Un skill installé par un autre outil n'est pas dans le dossier des agents : le
        // catalogue dit où il est, et il se lit avec les mêmes gardes.
        Err(refusal) if refusal.status == 404 && kind == "skill" => {
            let external = crate::skills::agents_dir().and_then(|agents| {
                crate::skills::external_skill_dir(&agents, dirs::home_dir().as_deref(), &name)
            });
            match external {
                Some(dir) => manage::skill_at(&dir, &name, "external", file.as_deref()),
                None => Err(refusal),
            }
        }
        other => other,
    };
    match found {
        Ok(item) => Reply::ok(item),
        Err(refusal) => {
            let code = match refusal.status {
                404 => "not_found",
                400 => "invalid",
                _ => "unreadable",
            };
            Reply::error(refusal.status, code, refusal.message)
        }
    }
}

/// `GET /api/agents/profiles` : les familles de skills, les projets et ce que chacun garde.
pub fn profiles() -> Reply {
    match profiles::view() {
        Ok(view) => Reply::ok(view),
        Err(error) => Reply::error(500, "failed", error),
    }
}

// ─── Ce qui vient de la page ─────────────────────────────────────────────

fn name_chars(text: &str, extra: &[char]) -> bool {
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

/// Un nom de skill : un seul nom de dossier, lettres, chiffres, `-` et `_`.
fn valid_skill_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with('-') && name_chars(name, &['-', '_'])
}

/// Un dépôt que la page peut demander : `owner/repo`, `owner/repo@skill` ou une adresse
/// https sans identifiants. Tout le reste est refusé : chemin local, `file:`, `ssh:`,
/// `git@hôte:`, et tout ce qui commence par `-` (une option de `git`).
pub fn valid_repo(repo: &str) -> Result<(), String> {
    const FORMS: &str = "repo must be owner/repo, owner/repo@skill or an https:// Git address";
    if repo.is_empty() || repo.chars().count() > MAX_REPO_CHARS {
        return Err(FORMS.into());
    }
    if repo.starts_with('-') || repo.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(FORMS.into());
    }
    if let Some(rest) = repo.strip_prefix("https://") {
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host_ok =
            !host.is_empty() && !host.starts_with(['-', '.']) && name_chars(host, &['.', '-', ':']);
        let path_ok = !path.is_empty()
            && !path
                .split('/')
                .any(|part| part == ".." || part.starts_with('-'))
            && name_chars(path, &['.', '-', '_', '~', '/', '%', '+']);
        return if host_ok && path_ok {
            Ok(())
        } else {
            Err(format!(
                "{} (an https address holds a host and a path, no user name, password or query)",
                FORMS
            ))
        };
    }
    if repo.contains(':') {
        return Err(FORMS.into());
    }
    let (location, skill) = match repo.split_once('@') {
        Some((location, skill)) => (location, Some(skill)),
        None => (repo, None),
    };
    let part = |text: &str| {
        !text.is_empty() && !text.starts_with(['.', '-']) && name_chars(text, &['-', '_', '.'])
    };
    let location_ok = location
        .split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name));
    if location_ok && skill.is_none_or(valid_skill_name) {
        Ok(())
    } else {
        Err(FORMS.into())
    }
}

/// Un dossier dans un dépôt : relatif, sans `..`, et jamais une option.
fn valid_repo_path(path: &str) -> bool {
    path.len() <= MAX_REPO_PATH_CHARS
        && manage::valid_relative_file(path)
        && !path.split('/').any(|part| part.starts_with('-'))
}

/// Un nom de branche Git, sans rien qui se lise comme une option ou sorte des références.
fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= MAX_BRANCH_CHARS
        && !branch.starts_with(['-', '/', '.'])
        && !branch.ends_with(['/', '.'])
        && !branch.contains("..")
        && !branch.contains("//")
        && name_chars(branch, &['.', '-', '_', '/'])
}

/// Le champ `key` du corps : une chaîne non vide, ou absent. Un autre type est refusé.
fn text_field<'a>(data: &'a Value, key: &str) -> Result<Option<&'a str>, Reply> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text)),
        Some(_) => Err(Reply::invalid(format!(
            "{} must be a non-empty string",
            key
        ))),
    }
}

fn required_field<'a>(data: &'a Value, key: &str) -> Result<&'a str, Reply> {
    text_field(data, key)?.ok_or_else(|| Reply::invalid(format!("{} is required", key)))
}

fn parse_body(body: &str) -> Result<Value, Reply> {
    if body.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(body) {
        Ok(data) if data.is_object() => Ok(data),
        Ok(_) => Err(Reply::invalid("The request body must be a JSON object")),
        Err(_) => Err(Reply::invalid("The request body is not valid JSON")),
    }
}

// ─── Une écriture à la fois ──────────────────────────────────────────────

static RUNNING: Mutex<Option<&'static str>> = Mutex::new(None);

/// L'écriture en cours. Libérée quand la valeur est abandonnée, y compris si la requête
/// l'est en route.
#[derive(Debug)]
struct Running;

impl Running {
    fn begin(operation: &'static str) -> Result<Running, Reply> {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = *running {
            return Err(Reply {
                status: 409,
                body: json!({
                    "error": format!(
                        "Another operation on your skills and plugins is running ({}). Try again when it has finished.",
                        current
                    ),
                    "code": "busy",
                    "running": current,
                }),
            });
        }
        *running = Some(operation);
        Ok(Running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Lance `McpHub agents <args> --json` et rend son code de sortie et le document JSON de sa
/// sortie standard. Le processus et ses descendants (`git`, `claude`) sont arrêtés au bout
/// de `limit`.
async fn run_child(args: &[&str], limit: Duration) -> Result<(i32, Value), Reply> {
    let label = format!(
        "McpHub agents {}",
        args.first().copied().unwrap_or_default()
    );
    let exe = std::env::current_exe().map_err(|e| {
        Reply::error(
            500,
            "failed",
            format!("Cannot find the McpHub binary to run {}: {}", label, e),
        )
    })?;
    let mut command = tokio::process::Command::new(exe);
    command
        .arg("agents")
        .args(args)
        .arg("--json")
        // Personne n'est là pour taper un mot de passe : Git doit échouer, pas attendre.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Son propre groupe : l'arrêter arrête aussi le `git` ou le `claude` qu'il a lancé.
    #[cfg(unix)]
    command.process_group(0);
    let child = command
        .spawn()
        .map_err(|e| Reply::error(500, "failed", format!("Cannot start {}: {}", label, e)))?;
    let group = child.id();
    let output = child.wait_with_output();
    tokio::pin!(output);
    let output = match tokio::time::timeout(limit, &mut output).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return Err(Reply::error(
                500,
                "failed",
                format!("{} could not be followed: {}", label, e),
            ))
        }
        Err(_) => {
            #[cfg(unix)]
            if let Some(group) = group.and_then(|id| libc::pid_t::try_from(id).ok()) {
                // SAFETY : `killpg` n'agit que sur le groupe du processus enfant, encore à
                // nous tant que sa sortie n'a pas été récoltée.
                unsafe {
                    libc::killpg(group, libc::SIGKILL);
                }
            }
            #[cfg(not(unix))]
            let _ = group;
            return Err(Reply::error(
                504,
                "timeout",
                format!(
                    "{} did not finish within {} s and was stopped.",
                    label,
                    limit.as_secs()
                ),
            ));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    match serde_json::from_str::<Value>(stdout.trim()) {
        Ok(value) if value.is_object() => Ok((output.status.code().unwrap_or(-1), value)),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: String = {
                let chars: Vec<char> = stderr.trim().chars().collect();
                let start = chars.len().saturating_sub(STDERR_SHOWN_CHARS);
                chars[start..].iter().collect()
            };
            Err(Reply {
                status: 500,
                body: json!({
                    "error": format!("{} ended without a readable result ({}).", label, output.status),
                    "code": "failed",
                    "detail": tail,
                }),
            })
        }
    }
}

/// La réponse HTTP d'une commande : son document tel quel, avec le code qui correspond à
/// son champ `code` quand elle a refusé.
fn reply_of((exit, value): (i32, Value)) -> Reply {
    if exit == 0 {
        return Reply::ok(value);
    }
    let status = match value["code"].as_str() {
        Some("invalid") => 400,
        Some("not_found") => 404,
        Some("busy" | "not_set_up" | "conflict" | "nothing_staged" | "no_backup" | "disabled") => {
            409
        }
        Some("fetch_failed") => 502,
        _ => 500,
    };
    Reply {
        status,
        body: value,
    }
}

async fn run(args: &[&str], limit: Duration) -> Reply {
    match run_child(args, limit).await {
        Ok(answer) => reply_of(answer),
        Err(reply) => reply,
    }
}

// ─── Synchronisation de fond ─────────────────────────────────────────────

/// Une synchronisation qui n'a rien à faire coûte environ 0,1 s de processeur (mesuré sur un
/// dossier de 87 skills et 3 plugins, 21 Mo, binaire de release, lancement du processus
/// compris) : toutes les deux minutes, c'est moins de 0,1 % d'un cœur, et un skill ajouté à
/// la main est branché en deux minutes au plus.
const AUTO_SYNC_EVERY: Duration = Duration::from_secs(120);
/// Première passe peu après le démarrage, une fois les serveurs lancés.
const AUTO_SYNC_FIRST: Duration = Duration::from_secs(30);
/// Après une passe en erreur (un fichier verrouillé, une commande `claude` en échec), la
/// suivante attend : la synchronisation réessaie tout à chaque fois.
const AUTO_SYNC_AFTER_ERROR: Duration = Duration::from_secs(30 * 60);
/// Remplace les trois délais, en secondes (essais).
const AUTO_SYNC_EVERY_VARIABLE: &str = "MCPHUB_AGENTS_SYNC_EVERY";

/// Le réglage `agents.autoSync` de `config.json`, vrai tant qu'il n'y est pas écrit `false`.
/// Relu à chaque passe : l'interrupteur de la page agit sans redémarrer.
fn auto_sync_setting() -> bool {
    let config = std::fs::read_to_string(crate::instance::hub_dir().join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    config.and_then(|config| config.pointer("/settings/agents/autoSync").cloned())
        != Some(json!(false))
}

/// Faut-il synchroniser en fond ? Seulement le dossier du hub, une fois branché : à l'ancien
/// emplacement, MemoryPilot le fait à chaque début de session, et les deux se marcheraient
/// dessus.
fn auto_sync_wanted(enabled: bool, location: layout::Location, set_up: bool) -> bool {
    enabled && location == layout::Location::Hub && set_up
}

/// Une passe de fond : la synchronisation (qui n'écrit rien quand rien n'a changé), puis la
/// mise à jour automatique quand elle est due, puis les « project skills ». Sautée quand une
/// écriture, une passe de mise à jour ou un déménagement du dossier est en cours. Faux quand
/// la synchronisation a rendu des erreurs.
async fn auto_sync_pass() -> bool {
    let sync_wanted = auto_sync_wanted(auto_sync_setting(), layout::location(), sync::is_set_up());
    let project_skills = profiles::background_command();
    if (!sync_wanted && project_skills.is_none()) || mcp_hub::agents::updates_locked() {
        return true;
    }
    let Ok(_running) = Running::begin("background sync") else {
        return true;
    };
    let synced = !sync_wanted || sync_and_update().await;
    if let Some(command) = project_skills {
        project_skills_pass(command).await;
    }
    synced
}

/// La synchronisation, puis la mise à jour automatique quand elle est due. Faux quand la
/// synchronisation a rendu des erreurs.
async fn sync_and_update() -> bool {
    match run_child(&["sync"], SYNC_LIMIT).await {
        Ok((_, value)) => {
            if value["errors"].as_array().is_some_and(|e| !e.is_empty()) {
                return false;
            }
        }
        Err(reply) => {
            eprintln!(
                "[McpHub][WARN] agents: background sync: {}",
                reply.failure().unwrap_or_default()
            );
            return false;
        }
    }
    if !auto_update::due() {
        return true;
    }
    match run_child(&["auto-update"], CHECK_LIMIT).await {
        Ok((0, _)) => {}
        Ok((_, value)) => eprintln!(
            "[McpHub][WARN] agents: background update: {}",
            value["error"].as_str().unwrap_or("failed")
        ),
        Err(reply) => eprintln!(
            "[McpHub][WARN] agents: background update: {}",
            reply.failure().unwrap_or_default()
        ),
    }
    true
}

/// Les « project skills » de la passe de fond : `apply` quand le réglage est allumé, `clear`
/// quand il vient d'être éteint. Une passe à vide coûte environ 20 ms de processeur et n'écrit
/// rien (mesuré sur 30 projets et 111 skills, binaire de release, lancement du processus
/// compris, médiane de 30 passes) : toutes les deux minutes, c'est négligeable. Un refus (fichier suivi par git, JSON invalide) n'est pas une erreur de la
/// passe : il est noté dans l'état du projet, que la page montre.
async fn project_skills_pass(command: &str) {
    match run_child(&["profiles", command], SYNC_LIMIT).await {
        Ok((0, _)) => {}
        Ok((_, value)) => eprintln!(
            "[McpHub][WARN] agents: project skills: {}",
            value["error"].as_str().unwrap_or("failed")
        ),
        Err(reply) => eprintln!(
            "[McpHub][WARN] agents: project skills: {}",
            reply.failure().unwrap_or_default()
        ),
    }
}

/// Boucle du démon : garde les outils branchés sur le dossier des agents.
pub async fn auto_sync_loop() {
    let forced = std::env::var(AUTO_SYNC_EVERY_VARIABLE)
        .ok()
        .and_then(|secs| secs.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs);
    tokio::time::sleep(forced.unwrap_or(AUTO_SYNC_FIRST)).await;
    loop {
        let wait = if auto_sync_pass().await {
            AUTO_SYNC_EVERY
        } else {
            AUTO_SYNC_AFTER_ERROR
        };
        tokio::time::sleep(forced.unwrap_or(wait)).await;
    }
}

// ─── Écritures ───────────────────────────────────────────────────────────

/// Une route d'écriture de `/api/agents/`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Write {
    TestExecutable,
    SetExecutable,
    Sync,
    ImportSubagents,
    Check,
    ApplyUpdate,
    StageSkill,
    ApplySkill,
    Rollback,
    Settings,
    EnforcedDenyAdd,
    EnforcedDenyRemove,
    EnforcedCodexAdd,
    EnforcedCodexRemove,
    ToolConnect,
    ToolDisconnect,
    ProfilesEdit,
    ProfilesPreview,
    ProfilesApply,
    ProfilesClear,
}

impl Write {
    /// La route `method path`, ou le refus à rendre : 404 pour un chemin inconnu, 405 pour
    /// une méthode que le chemin n'accepte pas.
    pub fn route(method: &str, path: &str) -> Result<Write, Reply> {
        let (expected, write) = match path {
            "/api/agents/executables/test" => ("POST", Write::TestExecutable),
            "/api/agents/executables" => ("PUT", Write::SetExecutable),
            "/api/agents/sync" => ("POST", Write::Sync),
            "/api/agents/subagents/import" => ("POST", Write::ImportSubagents),
            "/api/agents/updates/check" => ("POST", Write::Check),
            "/api/agents/updates/apply" => ("POST", Write::ApplyUpdate),
            "/api/agents/skills/stage" => ("POST", Write::StageSkill),
            "/api/agents/skills/apply" => ("POST", Write::ApplySkill),
            "/api/agents/rollback" => ("POST", Write::Rollback),
            "/api/agents/settings" => ("PUT", Write::Settings),
            "/api/agents/enforced/deny" => ("POST", Write::EnforcedDenyAdd),
            "/api/agents/enforced/deny/remove" => ("POST", Write::EnforcedDenyRemove),
            "/api/agents/enforced/codex" => ("POST", Write::EnforcedCodexAdd),
            "/api/agents/enforced/codex/remove" => ("POST", Write::EnforcedCodexRemove),
            "/api/agents/tools/connect" => ("POST", Write::ToolConnect),
            "/api/agents/tools/disconnect" => ("POST", Write::ToolDisconnect),
            "/api/agents/profiles" => ("PUT", Write::ProfilesEdit),
            "/api/agents/profiles/preview" => ("POST", Write::ProfilesPreview),
            "/api/agents/profiles/apply" => ("POST", Write::ProfilesApply),
            "/api/agents/profiles/clear" => ("POST", Write::ProfilesClear),
            "/api/agents/status" | "/api/agents/item" => {
                return Err(Reply::error(405, "method", "Method not allowed"))
            }
            _ => return Err(Reply::error(404, "not_found", "Not found")),
        };
        if method == expected {
            Ok(write)
        } else {
            Err(Reply::error(405, "method", "Method not allowed"))
        }
    }

    /// Nom de l'action au journal d'audit.
    pub fn action(self) -> &'static str {
        match self {
            Write::TestExecutable => "agents.executable.test",
            Write::SetExecutable => "agents.executable.set",
            Write::Sync => "agents.sync",
            Write::ImportSubagents => "agents.subagents.import",
            Write::Check => "agents.updates.check",
            Write::ApplyUpdate => "agents.updates.apply",
            Write::StageSkill => "agents.skills.stage",
            Write::ApplySkill => "agents.skills.apply",
            Write::Rollback => "agents.rollback",
            Write::Settings => "agents.settings",
            Write::EnforcedDenyAdd => "agents.enforced.deny.add",
            Write::EnforcedDenyRemove => "agents.enforced.deny.remove",
            Write::EnforcedCodexAdd => "agents.enforced.codex.add",
            Write::EnforcedCodexRemove => "agents.enforced.codex.remove",
            Write::ToolConnect => "agents.tools.connect",
            Write::ToolDisconnect => "agents.tools.disconnect",
            Write::ProfilesEdit => "agents.profiles.edit",
            Write::ProfilesPreview => "agents.profiles.preview",
            Write::ProfilesApply => "agents.profiles.apply",
            Write::ProfilesClear => "agents.profiles.clear",
        }
    }
}

/// Ce qu'une écriture a rendu, et ce que le journal d'audit en retient : l'action et ce sur
/// quoi elle a porté, une fois validé (jamais un texte reçu tel quel).
pub struct Outcome {
    pub reply: Reply,
    pub action: String,
}

fn outcome(write: Write, subject: Option<&str>, reply: Reply) -> Outcome {
    Outcome {
        reply,
        action: match subject {
            Some(subject) => format!("{}:{}", write.action(), subject),
            None => write.action().to_string(),
        },
    }
}

/// `POST /api/agents/updates/check` : prépare les mises à jour des skills puis des plugins
/// de tiers, sans rien appliquer.
async fn check() -> Reply {
    let mut items = Vec::new();
    for command in ["update-skills", "update-plugins"] {
        match run_child(&[command], CHECK_LIMIT).await {
            Ok((0, value)) => items.extend(value["items"].as_array().cloned().unwrap_or_default()),
            Ok(answer) => return reply_of(answer),
            Err(reply) => return reply,
        }
    }
    let count = |status: &str| items.iter().filter(|item| item["status"] == status).count();
    Reply::ok(json!({
        "updates": count("update"),
        "up_to_date": count("up_to_date"),
        "errors": count("error"),
        "diff_limit_bytes": manage::DIFF_LIMIT_BYTES,
        "items": items,
    }))
}

/// `PUT /api/agents/settings` : `{auto?, delay_days?, trusted?}`.
fn settings(data: &Value) -> (Option<String>, Reply) {
    let Some(fields) = data.as_object().filter(|fields| !fields.is_empty()) else {
        return (
            None,
            Reply::invalid("Pass at least one of auto, delay_days and trusted"),
        );
    };
    if let Some(unknown) = fields
        .keys()
        .find(|key| !matches!(key.as_str(), "auto" | "delay_days" | "trusted"))
    {
        return (
            None,
            Reply::invalid(format!(
                "Unknown setting '{}': only auto, delay_days and trusted exist",
                unknown.chars().take(40).collect::<String>()
            )),
        );
    }
    let keys = fields.keys().cloned().collect::<Vec<_>>().join(",");
    let refuse = |reply: Reply| (Some(keys.clone()), reply);
    let mut change = auto_update::SettingsChange::default();
    match fields.get("auto") {
        None => {}
        Some(Value::Bool(auto)) => change.auto = Some(*auto),
        Some(_) => return refuse(Reply::invalid("auto must be true or false")),
    }
    match fields.get("delay_days") {
        None => {}
        Some(days) => match days.as_u64().filter(|d| *d <= auto_update::MAX_DELAY_DAYS) {
            Some(days) => change.delay_days = Some(days),
            None => {
                return refuse(Reply::invalid(format!(
                    "delay_days must be a whole number of days from 0 to {}",
                    auto_update::MAX_DELAY_DAYS
                )))
            }
        },
    }
    if let Some(trusted) = fields.get("trusted") {
        let names: Option<Vec<String>> = trusted.as_array().and_then(|names| {
            names
                .iter()
                .map(|name| name.as_str().map(String::from))
                .collect()
        });
        let Some(names) = names.filter(|names| names.iter().all(|n| manage::valid_item_name(n)))
        else {
            return refuse(Reply::invalid(
                "trusted must be a list of skill and plugin folder names",
            ));
        };
        let Some(agents) = crate::skills::agents_dir() else {
            return refuse(Reply::error(500, "failed", "Cannot find home directory"));
        };
        let followed = auto_update::followed_names(&agents);
        if let Some(unknown) = names.iter().find(|name| !followed.contains(name)) {
            return refuse(Reply::invalid(format!(
                "'{}' is not a third-party skill or plugin followed for updates",
                unknown
            )));
        }
        change.trusted = Some(names);
    }
    if change.auto.is_some() && auto_update::auto_forced() {
        return refuse(Reply::error(
            409,
            "forced",
            "Automatic updates are set by an environment variable (MCPHUB_AGENTS_AUTO_UPDATE): remove it to change this here.",
        ));
    }
    match auto_update::save_settings(&change) {
        Ok(saved) => refuse(Reply::ok(json!({
            "ok": true,
            "auto_update": {
                "auto": saved.auto,
                "auto_forced": auto_update::auto_forced(),
                "delay_days": saved.delay_days,
                "max_delay_days": auto_update::MAX_DELAY_DAYS,
                "trusted": saved.trusted,
            },
        }))),
        Err(error) => refuse(Reply::error(500, "failed", error)),
    }
}

async fn test_executable(id: &str) -> Result<Value, String> {
    use mcp_hub::agents::executable;
    use tokio::io::AsyncReadExt;
    let home = dirs::home_dir().ok_or("Home directory unavailable")?;
    let bin = executable::resolve(&home, id, &executable::overrides()?, true)?
        .ok_or("Executable not found")?;
    let mut child = tokio::process::Command::new(&bin.path)
        .arg("--version")
        .current_dir(&home)
        .env("PATH", executable::search_path(&bin)?)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Cannot start this executable")?;
    let mut output = child
        .stdout
        .take()
        .ok_or("Missing version output")?
        .take(4096);
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(6), async {
        output.read_to_end(&mut bytes).await?;
        child.wait().await
    })
    .await
    .map_err(|_| "The version check timed out")?
    .map_err(|_| "Cannot read the version")?
    .success()
    .then_some(())
    .ok_or("The version check failed")?;
    let text = String::from_utf8_lossy(&bytes);
    let version = text
        .split_ascii_whitespace()
        .map(|word| word.trim_start_matches('v'))
        .find(|word| {
            word.len() < 48
                && word.split('.').count() >= 2
                && word
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
        .ok_or("No readable version reported")?;
    Ok(json!({"path":bin.path,"resolved":bin.real,"version":version,"state":"tested"}))
}

fn set_executable(id: &str, path: &str) -> Result<Value, String> {
    use mcp_hub::agents::executable;
    executable::validate_setting(id, path)?;
    let mut config = executable::overrides()?;
    if path.is_empty() {
        config
            .as_object_mut()
            .ok_or("Invalid executable configuration")?
            .remove(id);
    } else {
        config[id] = json!(path);
    }
    crate::config::write_raw_atomic(&executable::config_path(), &config)?;
    executable::listing()
}

/// Exécute une écriture demandée par la page. `body` est le corps de la requête.
pub async fn write(write: Write, body: &str) -> Outcome {
    let data = match parse_body(body) {
        Ok(data) => data,
        Err(reply) => return outcome(write, None, reply),
    };
    // Tout est validé avant de prendre la place : une requête refusée n'en bloque aucune.
    match write {
        Write::TestExecutable | Write::SetExecutable => {
            let Some(id) = data.get("id").and_then(Value::as_str) else {
                return outcome(write, None, Reply::invalid("An agent is required"));
            };
            let _guard = match Running::begin("executable check") {
                Ok(guard) => guard,
                Err(busy) => return outcome(write, None, busy),
            };
            let checked = if write == Write::TestExecutable {
                test_executable(id).await
            } else if let Some(path) = data.get("path").and_then(Value::as_str) {
                set_executable(id, path)
            } else {
                Err("A path is required".into())
            };
            match checked {
                Ok(body) => outcome(write, Some(id), Reply::ok(body)),
                Err(error) => outcome(write, None, Reply::invalid(error)),
            }
        }
        Write::Sync => {
            let reply = match Running::begin("sync") {
                Ok(_running) => run(&["sync"], SYNC_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, None, reply)
        }
        Write::ImportSubagents => {
            let reply = match Running::begin("import subagents") {
                Ok(_running) => run(&["import-subagents"], SYNC_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, None, reply)
        }
        Write::Check => {
            let reply = match Running::begin("check for updates") {
                Ok(_running) => check().await,
                Err(busy) => busy,
            };
            outcome(write, None, reply)
        }
        Write::ApplyUpdate => {
            let fields = required_field(&data, "kind").and_then(|kind| {
                let name = required_field(&data, "name")?;
                let kind = manage::Kind::parse(kind)
                    .ok_or_else(|| Reply::invalid("kind must be skill or plugin"))?;
                if !manage::valid_item_name(name) {
                    return Err(Reply::invalid("name must be the folder name of one item"));
                }
                Ok((kind, name))
            });
            let (kind, name) = match fields {
                Ok(fields) => fields,
                Err(reply) => return outcome(write, None, reply),
            };
            let command = match kind {
                manage::Kind::Skill => "update-skills",
                manage::Kind::Plugin => "update-plugins",
            };
            let reply = match Running::begin("apply an update") {
                Ok(_running) => run(&[command, name, "--apply"], APPLY_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, Some(&format!("{}/{}", kind.label(), name)), reply)
        }
        Write::StageSkill => {
            let fields = required_field(&data, "repo").and_then(|repo| {
                valid_repo(repo).map_err(Reply::invalid)?;
                let skill = text_field(&data, "skill")?;
                let path = text_field(&data, "path")?;
                let branch = text_field(&data, "branch")?;
                if skill.is_some_and(|skill| !valid_skill_name(skill)) {
                    return Err(Reply::invalid(
                        "skill must be one name: letters, digits, - and _",
                    ));
                }
                if path.is_some_and(|path| !valid_repo_path(path)) {
                    return Err(Reply::invalid(
                        "path must be a folder inside the repository, without '..'",
                    ));
                }
                if branch.is_some_and(|branch| !valid_branch(branch)) {
                    return Err(Reply::invalid("branch is not a Git branch name"));
                }
                Ok((repo, skill, path, branch))
            });
            let (repo, skill, path, branch) = match fields {
                Ok(fields) => fields,
                Err(reply) => return outcome(write, None, reply),
            };
            let mut args = vec!["add-skill", repo];
            for (flag, value) in [("--skill", skill), ("--path", path), ("--branch", branch)] {
                if let Some(value) = value {
                    args.extend([flag, value]);
                }
            }
            let reply = match Running::begin("fetch a skill") {
                Ok(_running) => run(&args, STAGE_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, Some(repo), reply)
        }
        Write::ApplySkill => {
            let fields = required_field(&data, "name").and_then(|name| {
                let repo = required_field(&data, "repo")?;
                valid_repo(repo).map_err(Reply::invalid)?;
                if !valid_skill_name(name) {
                    return Err(Reply::invalid(
                        "name must be one skill name: letters, digits, - and _",
                    ));
                }
                Ok((name, repo))
            });
            let (name, repo) = match fields {
                Ok(fields) => fields,
                Err(reply) => return outcome(write, None, reply),
            };
            let reply = match Running::begin("install a skill") {
                Ok(_running) => {
                    run(
                        &["add-skill", repo, "--skill", name, "--apply"],
                        APPLY_LIMIT,
                    )
                    .await
                }
                Err(busy) => busy,
            };
            outcome(write, Some(name), reply)
        }
        Write::Rollback => {
            let name = match required_field(&data, "name") {
                Ok(name) if manage::valid_item_name(name) => name,
                Ok(_) => {
                    return outcome(
                        write,
                        None,
                        Reply::invalid("name must be the folder name of one item"),
                    )
                }
                Err(reply) => return outcome(write, None, reply),
            };
            let reply = match Running::begin("undo an update") {
                Ok(_running) => run(&["rollback-update", name], APPLY_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, Some(name), reply)
        }
        Write::Settings => {
            let (keys, reply) = match Running::begin("save settings") {
                Ok(_running) => settings(&data),
                Err(busy) => (None, busy),
            };
            outcome(write, keys.as_deref(), reply)
        }
        Write::EnforcedDenyAdd | Write::EnforcedDenyRemove => {
            let adding = write == Write::EnforcedDenyAdd;
            let rule = required_field(&data, "rule").and_then(|rule| {
                let rule = rule.trim();
                if rule.chars().count() > MAX_RULE_CHARS || rule.chars().any(char::is_control) {
                    return Err(Reply::invalid(format!(
                        "rule must be one line of at most {} characters",
                        MAX_RULE_CHARS
                    )));
                }
                // Un retrait n'a pas à être une règle valide : une règle écrite à la main
                // dans le fichier source doit pouvoir en sortir.
                if adding || rule.is_empty() {
                    enforced::check_rule(rule).map_err(Reply::invalid)?;
                }
                // Passée en argument d'une commande : jamais prise pour une option.
                if rule.starts_with("--") {
                    return Err(Reply::invalid("rule cannot start with --"));
                }
                Ok(rule)
            });
            let rule = match rule {
                Ok(rule) => rule,
                Err(reply) => return outcome(write, None, reply),
            };
            let (command, label) = if adding {
                ("add-deny", "add an enforced setting")
            } else {
                ("remove-deny", "remove an enforced setting")
            };
            let reply = match Running::begin(label) {
                Ok(_running) => run(&["enforced", command, rule], SYNC_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, Some(rule), reply)
        }
        Write::EnforcedCodexAdd | Write::EnforcedCodexRemove => {
            let adding = write == Write::EnforcedCodexAdd;
            let setting = match codex_setting(&data, adding) {
                Ok(setting) => setting,
                Err(reply) => return outcome(write, None, reply),
            };
            let (command, label) = if adding {
                ("add-codex", "add an enforced setting")
            } else {
                ("remove-codex", "remove an enforced setting")
            };
            let mut args = vec!["enforced", command];
            match &setting {
                Setting::Server { server } => args.extend(["server", server.as_str()]),
                Setting::Tool { server, tool } => args.extend(["tool", server, tool]),
                Setting::Plugin { plugin } => args.extend(["plugin", plugin.as_str()]),
            }
            let reply = match Running::begin(label) {
                Ok(_running) => run(&args, SYNC_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, Some(&args[2..].join(" ")), reply)
        }
        Write::ToolConnect | Write::ToolDisconnect => {
            // Un seul outil, et seulement un identifiant connu : il part en argument de
            // `--tools`, où une virgule en nommerait plusieurs.
            let tool = match required_field(&data, "tool") {
                Ok(tool) if sync::known_tool(tool) => tool,
                Ok(_) => {
                    return outcome(
                        write,
                        None,
                        Reply::invalid("tool must be the id of one tool McpHub can connect"),
                    )
                }
                Err(reply) => return outcome(write, None, reply),
            };
            // Brancher crée le dossier des agents s'il manque : c'est le premier geste d'un
            // nouvel utilisateur, qui n'a jamais lancé `McpHub agents setup`.
            let (command, label) = if write == Write::ToolConnect {
                ("setup", "connect a tool")
            } else {
                ("uninstall", "disconnect a tool")
            };
            let reply = match Running::begin(label) {
                Ok(_running) => run(&[command, "--tools", tool], SYNC_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, Some(tool), reply)
        }
        Write::ProfilesEdit => {
            let request = match profiles_edit_request(&data) {
                Ok(request) => request,
                Err(reply) => return outcome(write, None, reply),
            };
            let _running = match Running::begin("edit skill families") {
                Ok(running) => running,
                Err(busy) => return outcome(write, None, busy),
            };
            let Some(agents) = crate::skills::agents_dir() else {
                let reply = Reply::error(500, "failed", "Cannot find home directory");
                return outcome(write, None, reply);
            };
            let subject = match profiles::edit(&agents, &request) {
                Ok(subject) => subject,
                Err((code, message)) => {
                    let reply = reply_of((1, json!({"error": message, "code": code})));
                    return outcome(write, None, reply);
                }
            };
            // Allumée, la fonction suit aussitôt le fichier source : la page n'attend pas la
            // passe de fond pour montrer ce qui est écrit.
            let mut answer = json!({"ok": true});
            if profiles::enabled() {
                answer["applied"] = match run_child(&["profiles", "apply"], SYNC_LIMIT).await {
                    Ok((_, value)) => value,
                    Err(reply) => reply.body,
                };
            }
            outcome(write, Some(&subject), Reply::ok(answer))
        }
        Write::ProfilesPreview | Write::ProfilesApply | Write::ProfilesClear => {
            let folder = match profiles_folder(&data) {
                Ok(folder) => folder,
                Err(reply) => return outcome(write, None, reply),
            };
            let (label, command, dry_run) = match write {
                Write::ProfilesPreview => ("preview project skills", "apply", true),
                Write::ProfilesApply => ("apply project skills", "apply", false),
                _ => ("clear project skills", "clear", false),
            };
            let mut args = vec!["profiles", command];
            args.extend(folder);
            if dry_run {
                args.push("--dry-run");
            }
            let reply = match Running::begin(label) {
                Ok(_running) => run(&args, SYNC_LIMIT).await,
                Err(busy) => busy,
            };
            outcome(write, folder, reply)
        }
    }
}

/// Le dossier que nomme le corps d'une requête sur les « project skills », s'il en nomme
/// un : un chemin absolu d'une ligne. Il part en argument d'une commande, où un chemin absolu
/// n'est jamais pris pour une option.
fn profiles_folder(data: &Value) -> Result<Option<&str>, Reply> {
    let Some(folder) = text_field(data, "folder")? else {
        return Ok(None);
    };
    if folder.chars().count() > profiles::MAX_FOLDER_CHARS
        || folder.chars().any(char::is_control)
        || !std::path::Path::new(folder).is_absolute()
    {
        return Err(Reply::invalid(
            "folder must be the absolute path of one folder",
        ));
    }
    Ok(Some(folder))
}

/// Une modification des familles demandée par la page, réduite aux champs que son action
/// attend et validée : rien d'autre n'atteint le fichier source ni le journal d'audit.
fn profiles_edit_request(data: &Value) -> Result<Value, Reply> {
    const MAX_LISTED: usize = 20;
    let action = required_field(data, "action")?;
    let skill = || -> Result<&str, Reply> {
        let skill = required_field(data, "skill")?;
        if manage::valid_item_name(skill) {
            Ok(skill)
        } else {
            Err(Reply::invalid("skill must be the name of one skill"))
        }
    };
    let family = || -> Result<&str, Reply> {
        let family = required_field(data, "family")?;
        if profiles::valid_family_name(family) {
            Ok(family)
        } else {
            Err(Reply::invalid(
                "family must be one name: letters, digits, - and _",
            ))
        }
    };
    let listed = |key: &str, check: fn(&str) -> bool, what: &str| -> Result<Value, Reply> {
        match data.get(key) {
            None | Some(Value::Null) => Ok(Value::Null),
            Some(Value::Array(items))
                if items.len() <= MAX_LISTED
                    && items.iter().all(|item| item.as_str().is_some_and(check)) =>
            {
                Ok(json!(items))
            }
            Some(_) => Err(Reply::invalid(format!(
                "{} must list at most {} {}",
                key, MAX_LISTED, what
            ))),
        }
    };
    const FAMILIES: &str = "family names";
    let pattern = |text: &str| profiles::check_pattern(text).is_ok();
    match action {
        "core_add" | "core_remove" => Ok(json!({"action": action, "skill": skill()?})),
        "family_add" | "family_remove" => {
            Ok(json!({"action": action, "family": family()?, "skill": skill()?}))
        }
        "family_delete" => Ok(json!({"action": action, "family": family()?})),
        "family_save" => Ok(json!({
            "action": action,
            "family": family()?,
            "signs": listed("signs", profiles::valid_family_name, "built-in signs")?,
            "files": listed(
                "files",
                pattern,
                "file patterns: a relative path, * for any characters in a name, a final / for a folder",
            )?,
        })),
        // Un dossier disparu se retire par le nom sous lequel le fichier source le porte,
        // `~/...` compris : une ligne, jamais passée à une commande.
        "project_forget" => {
            let folder = required_field(data, "folder")?;
            if folder.chars().count() > profiles::MAX_FOLDER_CHARS
                || folder.chars().any(char::is_control)
            {
                return Err(Reply::invalid("folder must be the path of one folder"));
            }
            Ok(json!({"action": action, "folder": folder}))
        }
        "project_set" => {
            let folder = profiles_folder(data)?
                .ok_or_else(|| Reply::invalid("folder is required"))?;
            let off = match data.get("off") {
                None | Some(Value::Null) => Value::Null,
                Some(Value::Bool(off)) => json!(off),
                Some(_) => return Err(Reply::invalid("off must be true or false")),
            };
            Ok(json!({
                "action": action,
                "folder": folder,
                "force": listed("force", profiles::valid_family_name, FAMILIES)?,
                "exclude": listed("exclude", profiles::valid_family_name, FAMILIES)?,
                "off": off,
            }))
        }
        _ => Err(Reply::invalid(
            "action must be core_add, core_remove, family_save, family_delete, family_add, family_remove, project_set or project_forget",
        )),
    }
}

/// Le réglage de Codex que nomme le corps d'une requête : `form` (`server`, `tool` ou
/// `plugin`) et les noms que cette forme demande.
fn codex_setting(data: &Value, adding: bool) -> Result<Setting, Reply> {
    let name = |key: &str| -> Result<String, Reply> {
        let name = required_field(data, key)?.trim();
        if name.chars().count() > MAX_RULE_CHARS || name.chars().any(char::is_control) {
            return Err(Reply::invalid(format!(
                "{} must be one line of at most {} characters",
                key, MAX_RULE_CHARS
            )));
        }
        // Passé en argument d'une commande : jamais pris pour une option.
        if name.starts_with("--") {
            return Err(Reply::invalid(format!("{} cannot start with --", key)));
        }
        Ok(name.to_string())
    };
    let setting = match required_field(data, "form")? {
        "server" => Setting::Server {
            server: name("server")?,
        },
        "tool" => Setting::Tool {
            server: name("server")?,
            tool: name("tool")?,
        },
        "plugin" => Setting::Plugin {
            plugin: name("plugin")?,
        },
        _ => return Err(Reply::invalid("form must be server, tool or plugin")),
    };
    // Un retrait n'a pas à nommer un réglage acceptable : un réglage écrit à la main dans le
    // fichier source doit pouvoir en sortir. Un nom vide, lui, ne désigne rien.
    let empty = match &setting {
        Setting::Server { server } => server.is_empty(),
        Setting::Tool { server, tool } => server.is_empty() || tool.is_empty(),
        Setting::Plugin { plugin } => plugin.is_empty(),
    };
    if adding || empty {
        setting.check().map_err(Reply::invalid)?;
    }
    Ok(setting)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_synchronisation_de_fond_ne_tourne_que_sur_le_dossier_du_hub() {
        use layout::Location;
        assert!(auto_sync_wanted(true, Location::Hub, true));
        // À l'ancien emplacement, MemoryPilot synchronise encore.
        assert!(!auto_sync_wanted(true, Location::Legacy, true));
        assert!(!auto_sync_wanted(true, Location::Custom, true));
        // Pas encore branché, ou éteint dans les réglages.
        assert!(!auto_sync_wanted(true, Location::Hub, false));
        assert!(!auto_sync_wanted(false, Location::Hub, true));
    }

    #[test]
    fn un_depot_est_un_nom_github_ou_une_adresse_https() {
        for repo in [
            "owner/repo",
            "owner/repo@skill",
            "Owner-1/repo_name.js",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git",
            "https://gitlab.example.com:8443/group/sub/repo.git",
        ] {
            assert_eq!(valid_repo(repo), Ok(()), "{}", repo);
        }
        for repo in [
            "",
            "repo",
            "/tmp/repo",
            "./repo",
            "../repo",
            "~/repo",
            "file:///tmp/repo",
            "ssh://git@github.com/owner/repo",
            "git@github.com:owner/repo.git",
            "http://github.com/owner/repo",
            "git://github.com/owner/repo",
            "ext::sh -c touch% /tmp/x",
            "--upload-pack=touch /tmp/x",
            "-o/repo",
            "owner/-repo",
            "owner/repo/extra",
            "owner/repo@../x",
            "owner/repo@a@b",
            "owner/repo with space",
            "owner/repo\n",
            "https://",
            "https://github.com",
            "https://github.com/",
            "https://user:pass@github.com/owner/repo",
            "https://token@github.com/owner/repo",
            "https://github.com/owner/repo?x=1",
            "https://github.com/owner/../../etc",
            "https://github.com/--upload-pack=x/repo",
            "https://-host/owner/repo",
            "HTTPS://github.com/owner/repo",
            "C:\\repo",
        ] {
            assert!(valid_repo(repo).is_err(), "{:?} should be refused", repo);
        }
        assert!(valid_repo(&format!("owner/{}", "r".repeat(MAX_REPO_CHARS))).is_err());
    }

    #[test]
    fn les_champs_d_un_ajout_ne_sont_jamais_des_options() {
        assert!(valid_skill_name("release-notes_2"));
        for name in ["", "-x", "a/b", "a.b", "a b", "--apply"] {
            assert!(!valid_skill_name(name), "{:?}", name);
        }
        assert!(valid_repo_path("skills/release"));
        for path in ["", "/abs", "../x", "a/../b", "-x", "a/--json", "a\\b"] {
            assert!(!valid_repo_path(path), "{:?}", path);
        }
        for branch in ["main", "release/1.2", "feat_x-1"] {
            assert!(valid_branch(branch), "{}", branch);
        }
        for branch in [
            "",
            "-b",
            "--upload-pack=x",
            "a..b",
            "/a",
            "a/",
            "a b",
            "a//b",
            ".a",
        ] {
            assert!(!valid_branch(branch), "{:?}", branch);
        }
    }

    #[test]
    fn chaque_route_a_sa_methode() {
        assert_eq!(Write::route("POST", "/api/agents/sync"), Ok(Write::Sync));
        assert_eq!(
            Write::route("PUT", "/api/agents/settings"),
            Ok(Write::Settings)
        );
        assert_eq!(
            Write::route("POST", "/api/agents/tools/connect"),
            Ok(Write::ToolConnect)
        );
        assert_eq!(
            Write::route("POST", "/api/agents/tools/disconnect"),
            Ok(Write::ToolDisconnect)
        );
        assert_eq!(
            Write::route("POST", "/api/agents/subagents/import"),
            Ok(Write::ImportSubagents)
        );
        assert_eq!(
            Write::route("GET", "/api/agents/subagents/import")
                .unwrap_err()
                .status,
            405
        );
        assert_eq!(
            Write::route("GET", "/api/agents/sync").unwrap_err().status,
            405
        );
        assert_eq!(
            Write::route("POST", "/api/agents/settings")
                .unwrap_err()
                .status,
            405
        );
        assert_eq!(
            Write::route("POST", "/api/agents/status")
                .unwrap_err()
                .status,
            405
        );
        assert_eq!(
            Write::route("POST", "/api/agents/nothing")
                .unwrap_err()
                .status,
            404
        );
    }

    #[test]
    fn le_code_d_une_commande_donne_le_code_http() {
        let status = |code: &str| reply_of((1, json!({"error": "x", "code": code}))).status;
        assert_eq!(status("invalid"), 400);
        assert_eq!(status("not_found"), 404);
        assert_eq!(status("busy"), 409);
        assert_eq!(status("nothing_staged"), 409);
        assert_eq!(status("fetch_failed"), 502);
        assert_eq!(status("failed"), 500);
        assert_eq!(reply_of((0, json!({"ok": true}))).status, 200);
    }

    #[test]
    fn les_reglages_sont_valides_avant_d_etre_ecrits() {
        let refused = |body: Value| {
            let (_, reply) = settings(&body);
            assert_eq!(reply.status, 400, "{} -> {}", body, reply.body);
        };
        refused(json!({}));
        refused(json!({"auto": "yes"}));
        refused(json!({"delay_days": -1}));
        refused(json!({"delay_days": 31}));
        refused(json!({"delay_days": 2.5}));
        refused(json!({"delay_days": "3"}));
        refused(json!({"trusted": "demo"}));
        refused(json!({"trusted": ["../x"]}));
        refused(json!({"trusted": [3]}));
        refused(json!({"other": true}));
    }

    #[test]
    fn une_seule_ecriture_a_la_fois() {
        let first = Running::begin("sync").expect("libre");
        let refused = Running::begin("check for updates").expect_err("déjà une en cours");
        assert_eq!(refused.status, 409);
        assert_eq!(refused.body["code"], "busy");
        assert_eq!(refused.body["running"], "sync");
        drop(first);
        drop(Running::begin("check for updates").expect("libérée"));
    }
}
