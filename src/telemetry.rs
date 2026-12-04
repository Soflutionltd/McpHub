//! Rapports d'usage anonymes, allumés par défaut et coupables à tout moment (voir PRIVACY.md).
//!
//! Une fois par jour UTC complet, le démon principal envoie des compteurs : version, système,
//! nombre de serveurs actifs, appels, erreurs, réponses du cache, refus et durée moyenne par
//! serveur connu (nom d'une marque publique de `static/brands.js`, les autres regroupés sous
//! `other`), compteurs du client, applications des agents ramenées à une liste fixe, et
//! emplacements des plantages (fichier et ligne du code de McpHub, jamais le message).
//!
//! Jamais : arguments, résultats, invites, chemins, dossiers de travail, noms de tenants, de
//! projets ou de serveurs privés, textes d'erreur, nom de machine ou d'utilisateur, variables
//! d'environnement. L'identifiant est un jeton aléatoire (`telemetry-id`), sans lien avec la
//! machine ni avec `install-id`.
//!
//! Rien ne part avant 24 heures après l'avis écrit au premier démarrage (`telemetry-notice`),
//! et seuls les jours qui suivent celui de l'avis sont rapportés. Rien n'est ajouté au chemin
//! des appels d'outils : le rapport est tiré du journal d'audit et du fichier du client, une
//! fois par passe d'envoi, hors du fil des requêtes. Le seul élément toujours actif est le
//! crochet de plantage.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::stats::Calls;

/// Version du format envoyé ; le Worker refuse toute autre valeur.
pub const SCHEMA: u64 = 1;
pub const DEFAULT_URL: &str = "https://telemetry.soflution.com/v1/mcphub";

const NOTICE_FILE: &str = "telemetry-notice";
const ID_FILE: &str = "telemetry-id";
const STATE_FILE: &str = "telemetry-state.json";
const PANICS_FILE: &str = "telemetry-panics.jsonl";
const CLIENT_FILE: &str = "client-usage-stats.json";

const DAY_SECS: u64 = 86_400;
/// Délai entre l'avis et le premier envoi.
pub const NOTICE_DELAY_SECS: u64 = DAY_SECS;
/// Jours en attente gardés : les plus anciens sont abandonnés.
pub const MAX_PENDING_DAYS: usize = 7;
pub const MAX_BODY_BYTES: usize = 32 * 1024;
const FIRST_ATTEMPT: Duration = Duration::from_secs(10 * 60);
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PANIC_LINES: usize = 200;
const MAX_PANIC_ENTRIES: usize = 20;
/// Borne de chaque compteur, la même que celle du Worker.
pub const MAX_COUNT: u64 = 1_000_000_000;

/// Applications des agents, telles qu'elles sont rapportées.
pub const CLIENT_APPS: &[&str] = &[
    "claude-code",
    "claude-desktop",
    "cursor",
    "codex",
    "windsurf",
    "vscode",
    "zed",
    "other",
];

/// Seules clés possibles du rapport, à chaque niveau.
pub const PAYLOAD_KEYS: &[&str] = &[
    "schema",
    "id",
    "day",
    "version",
    "os",
    "arch",
    "enabledServers",
    "servers",
    "client",
    "clients",
    "panics",
];
pub const BUCKET_KEYS: &[&str] = &["calls", "errors", "cached", "denied", "avgMs"];
pub const CLIENT_KEYS: &[&str] = &["calls", "bootstrapCalls"];
pub const PANIC_KEYS: &[&str] = &["file", "line", "count"];
pub const OTHER: &str = "other";

// ---------------------------------------------------------------------------
// Marques publiques
// ---------------------------------------------------------------------------

/// `static/brands.js` est généré : `window.MCPHUB_BRANDS={"icons":{…},"own":{…}};`.
const BRANDS_JS: &str = include_str!("../static/brands.js");

/// Noms (en minuscules) des marques publiques : les clés de `icons` et de `own`. Un fichier
/// illisible donne une liste vide, et tout part alors sous `other`.
pub fn brand_names() -> &'static BTreeSet<String> {
    static NAMES: OnceLock<BTreeSet<String>> = OnceLock::new();
    NAMES.get_or_init(|| brands_from(BRANDS_JS))
}

fn brands_from(source: &str) -> BTreeSet<String> {
    let Some(start) = source
        .find("MCPHUB_BRANDS=")
        .map(|i| i + "MCPHUB_BRANDS=".len())
    else {
        return BTreeSet::new();
    };
    let body = source[start..].trim().trim_end_matches(';').trim_end();
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        return BTreeSet::new();
    };
    ["icons", "own"]
        .iter()
        .filter_map(|group| parsed.get(group).and_then(Value::as_object))
        .flat_map(|names| names.keys())
        .map(|name| name.to_ascii_lowercase())
        .collect()
}

/// Nom rapporté pour un serveur : le nom d'une marque publique, sinon `other`. Le suffixe
/// `@tenant` n'est jamais gardé.
pub fn bucket_of(server: &str) -> String {
    let name = server
        .split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if brand_names().contains(&name) {
        name
    } else {
        OTHER.to_string()
    }
}

/// Application d'un agent (`clientInfo.name`) ramenée à la liste fixe `CLIENT_APPS`.
pub fn client_app(name: &str) -> &'static str {
    let name = name.trim().to_ascii_lowercase().replace([' ', '_'], "-");
    if name.contains("claude-code") {
        "claude-code"
    } else if name == "claude-ai" || name.contains("claude-desktop") {
        "claude-desktop"
    } else if name.contains("cursor") {
        "cursor"
    } else if name.contains("codex") {
        "codex"
    } else if name.contains("windsurf") {
        "windsurf"
    } else if name.contains("visual-studio-code") || name.contains("vscode") {
        "vscode"
    } else if name == "zed" || name.starts_with("zed-") {
        "zed"
    } else {
        OTHER
    }
}

// ---------------------------------------------------------------------------
// Allumé ou coupé
// ---------------------------------------------------------------------------

/// Raison pour laquelle rien n'est envoyé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Off {
    Setting,
    EnvVar,
    DoNotTrack,
    DevBuild,
    NamedInstance,
    ConfigUnreadable,
}

impl Off {
    pub fn reason(self) -> &'static str {
        match self {
            Off::Setting => "settings.telemetry is false",
            Off::EnvVar => "MCPHUB_TELEMETRY is set to 0, false or off",
            Off::DoNotTrack => "DO_NOT_TRACK is set",
            Off::DevBuild => "development build",
            Off::NamedInstance => "named instance (only the main instance reports)",
            Off::ConfigUnreadable => {
                "config.json is unreadable or settings.telemetry is not true or false"
            }
        }
    }
}

/// `settings.telemetry` tel que lu dans `config.json` : `Ok(None)` s'il est absent.
pub type SettingRead = Result<Option<bool>, ()>;

/// Décision pure : chaque façon de couper l'emporte sur le réglage par défaut (allumé).
pub fn decide(
    setting: SettingRead,
    env: impl Fn(&str) -> Option<String>,
    dev_build: bool,
    named_instance: bool,
) -> Result<(), Off> {
    if dev_build {
        return Err(Off::DevBuild);
    }
    if named_instance {
        return Err(Off::NamedInstance);
    }
    if env("MCPHUB_TELEMETRY").is_some_and(|value| {
        let value = value.trim().to_ascii_lowercase();
        value == "0" || value == "false" || value == "off"
    }) {
        return Err(Off::EnvVar);
    }
    if env("DO_NOT_TRACK").is_some_and(|value| {
        let value = value.trim();
        !value.is_empty() && value != "0"
    }) {
        return Err(Off::DoNotTrack);
    }
    match setting {
        Err(()) => Err(Off::ConfigUnreadable),
        Ok(Some(false)) => Err(Off::Setting),
        Ok(_) => Ok(()),
    }
}

/// Réglage lu dans le fichier brut : rien n'est lu dans le Trousseau.
fn read_setting() -> SettingRead {
    match crate::config::read_raw(&crate::config::dedicated_config_path()) {
        Ok(None) => Ok(None),
        Ok(Some(config)) => match config.pointer("/settings/telemetry") {
            None => Ok(None),
            Some(Value::Bool(on)) => Ok(Some(*on)),
            Some(_) => Err(()),
        },
        Err(_) => Err(()),
    }
}

fn dev_build() -> bool {
    cfg!(debug_assertions)
        || std::env::current_exe()
            .map(|exe| exe.components().any(|c| c.as_os_str() == "target"))
            .unwrap_or(true)
}

/// État réel, relu à chaque appel (réglage, environnement, binaire, instance).
pub fn state() -> Result<(), Off> {
    decide(
        read_setting(),
        |key| std::env::var(key).ok(),
        dev_build(),
        crate::instance::current().name.is_some(),
    )
}

/// Adresse d'envoi : `MCPHUB_TELEMETRY_URL` si elle est donnée, en https seulement.
pub fn endpoint(env: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    match env("MCPHUB_TELEMETRY_URL").filter(|url| !url.trim().is_empty()) {
        None => Ok(DEFAULT_URL.to_string()),
        Some(url) if url.trim().starts_with("https://") => Ok(url.trim().to_string()),
        Some(_) => Err("MCPHUB_TELEMETRY_URL must start with https://".into()),
    }
}

// ---------------------------------------------------------------------------
// Fichiers locaux : avis, identifiant, état
// ---------------------------------------------------------------------------

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Jour UTC (`AAAA-MM-JJ`) d'un instant.
pub fn day_of(secs: u64) -> String {
    crate::audit::iso_utc(secs, 0)
        .get(..10)
        .unwrap_or_default()
        .to_string()
}

fn is_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
}

/// Instant de l'avis, s'il a été donné.
pub fn notice_time(dir: &Path) -> Option<u64> {
    fs::read_to_string(dir.join(NOTICE_FILE))
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

const NOTICE: &str = "[McpHub][TELEMETRY] Anonymous usage reports are on. Once a day, starting 24 hours from now, McpHub sends to telemetry.soflution.com: its version, OS, a random id, the number of enabled servers, and per day the count of calls, errors, cache hits, refusals and average duration per well-known public server (all others pooled as \"other\"), plus crash locations in McpHub's code. Never arguments, results, prompts, paths, names or error text. Turn it off with `McpHub telemetry off`, the dashboard switch, or MCPHUB_TELEMETRY=0 or DO_NOT_TRACK=1 in the daemon's environment. See exactly what is sent: `McpHub telemetry show`. Details: PRIVACY.md";

/// Écrit l'avis la première fois et le dit dans le journal du démon. Rend son instant.
fn ensure_notice(dir: &Path, now: u64) -> Option<u64> {
    if let Some(at) = notice_time(dir) {
        return Some(at);
    }
    fs::create_dir_all(dir).ok()?;
    fs::write(
        dir.join(NOTICE_FILE),
        format!("{} {}\n", now, crate::audit::iso_utc(now, 0)),
    )
    .ok()?;
    eprintln!("{}", NOTICE);
    Some(now)
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_id(dir: &Path) -> Option<String> {
    let id = fs::read_to_string(dir.join(ID_FILE)).ok()?;
    let id = id.trim();
    valid_id(id).then(|| id.to_string())
}

/// Nouvel identifiant aléatoire (32 octets du système), jamais tiré de la machine.
fn write_new_id(dir: &Path) -> Option<String> {
    let token = crate::http_guard::random_token()?;
    let id = token.trim_start_matches("mcphub_").to_string();
    if !valid_id(&id) {
        return None;
    }
    fs::create_dir_all(dir).ok()?;
    let path = dir.join(ID_FILE);
    fs::write(&path, format!("{}\n", id)).ok()?;
    crate::vault::restrict_permissions(&path);
    Some(id)
}

fn ensure_id(dir: &Path) -> Option<String> {
    read_id(dir).or_else(|| write_new_id(dir))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// Dernier jour envoyé (ou passé pendant que les rapports étaient coupés).
    #[serde(rename = "sentThrough", default)]
    sent_through: Option<String>,
}

fn read_state(dir: &Path) -> State {
    fs::read_to_string(dir.join(STATE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<State>(&text).ok())
        .map(|mut state| {
            state.sent_through = state.sent_through.filter(|day| is_day(day));
            state
        })
        .unwrap_or_default()
}

fn write_state(dir: &Path, state: &State) -> Result<(), String> {
    let value = serde_json::to_value(state).map_err(|e| e.to_string())?;
    crate::config::write_raw_atomic(&dir.join(STATE_FILE), &value)
}

/// Marque `day` comme traité, sans jamais revenir en arrière.
fn mark_through(dir: &Path, day: &str) -> Result<(), String> {
    let mut state = read_state(dir);
    if state
        .sent_through
        .as_deref()
        .is_some_and(|known| known >= day)
    {
        return Ok(());
    }
    state.sent_through = Some(day.to_string());
    write_state(dir, &state)
}

/// Rien n'est envoyé avant 24 heures après l'avis.
pub fn is_due(now: u64, notice: u64) -> bool {
    now >= notice.saturating_add(NOTICE_DELAY_SECS)
}

/// Jours UTC complets encore à envoyer, du plus ancien au plus récent : après le jour de l'avis
/// et après le dernier jour traité, au plus les `MAX_PENDING_DAYS` plus récents.
pub fn pending_days(now: u64, notice: u64, sent_through: Option<&str>) -> Vec<String> {
    let notice_day = day_of(notice);
    let floor = match sent_through {
        Some(sent) if sent > notice_day.as_str() => sent.to_string(),
        _ => notice_day,
    };
    let mut days: Vec<String> = (1..=MAX_PENDING_DAYS as u64)
        .filter_map(|back| now.checked_sub(back * DAY_SECS))
        .map(day_of)
        .filter(|day| *day > floor)
        .collect();
    days.reverse();
    days
}

// ---------------------------------------------------------------------------
// Plantages
// ---------------------------------------------------------------------------

/// Emplacement d'un plantage sans rien de la machine : un chemin relatif du code de McpHub, ou
/// `crate-version/…` pour une dépendance, ou `library/…` pour la bibliothèque de Rust. Un autre
/// chemin absolu ne garde que le nom du fichier.
pub fn sanitize_location(file: &str) -> Option<String> {
    let file = file.replace('\\', "/");
    let absolute = file.starts_with('/') || file.as_bytes().get(1) == Some(&b':');
    let kept = if !absolute {
        file.clone()
    } else if let Some(at) = file.find("/registry/src/") {
        // …/registry/src/<index>/<crate-version>/src/…
        let rest = &file[at + "/registry/src/".len()..];
        rest.split_once('/')?.1.to_string()
    } else if let Some(at) = file.find("/git/checkouts/") {
        let rest = &file[at + "/git/checkouts/".len()..];
        rest.split_once('/')?.1.split_once('/')?.1.to_string()
    } else if let Some(at) = file.find("/rustc/") {
        let rest = &file[at + "/rustc/".len()..];
        rest.split_once('/')?.1.to_string()
    } else {
        file.rsplit('/').next()?.to_string()
    };
    let safe = !kept.is_empty()
        && kept.len() <= 160
        && !kept.starts_with('/')
        && !kept.split('/').any(|part| part == ".." || part.is_empty())
        && kept
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'+'));
    safe.then_some(kept)
}

/// Ajoute l'emplacement d'un plantage (jour, fichier, ligne ; jamais le message) au fichier
/// local, qui garde les `MAX_PANIC_LINES` dernières lignes.
fn record_panic(dir: &Path, day: &str, file: &str, line: u32) {
    let Some(file) = sanitize_location(file) else {
        return;
    };
    let path = dir.join(PANICS_FILE);
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    lines.push(json!({"day": day, "file": file, "line": line}).to_string());
    let excess = lines.len().saturating_sub(MAX_PANIC_LINES);
    let mut text = lines[excess..].join("\n");
    text.push('\n');
    let _ = fs::write(&path, text);
}

/// Crochet de plantage, enchaîné avant celui déjà en place. Posé seulement quand les rapports
/// sont allumés au démarrage.
pub fn install_panic_hook() {
    if state().is_err() {
        return;
    }
    let dir = crate::instance::hub_dir();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(location) = info.location() {
            record_panic(&dir, &day_of(unix_now()), location.file(), location.line());
        }
        previous(info);
    }));
}

#[derive(Deserialize)]
struct PanicLine {
    day: String,
    file: String,
    line: u32,
}

/// Plantages par jour puis par emplacement.
type Panics = BTreeMap<String, BTreeMap<(String, u32), u64>>;

fn read_panics(dir: &Path) -> Panics {
    let mut panics = Panics::new();
    for line in fs::read_to_string(dir.join(PANICS_FILE))
        .unwrap_or_default()
        .lines()
    {
        let Ok(entry) = serde_json::from_str::<PanicLine>(line) else {
            continue;
        };
        // Relu aussi : un fichier édité à la main n'apporte rien d'autre qu'un emplacement sûr.
        let Some(file) = sanitize_location(&entry.file) else {
            continue;
        };
        if !is_day(&entry.day) {
            continue;
        }
        *panics
            .entry(entry.day)
            .or_default()
            .entry((file, entry.line))
            .or_default() += 1;
    }
    panics
}

// ---------------------------------------------------------------------------
// Rapport
// ---------------------------------------------------------------------------

/// Ce dont le rapport d'un jour est fait.
#[derive(Default)]
pub struct DayInputs<'a> {
    pub id: &'a str,
    pub day: &'a str,
    pub enabled_servers: u64,
    /// Appels du journal d'audit ce jour-là, par nom de serveur de la configuration.
    pub servers: Option<&'a BTreeMap<String, Calls>>,
    /// Entrée `byDay[day]` de `client-usage-stats.json`.
    pub client_day: Option<&'a Value>,
    /// Applications des agents vues ce jour-là (`clientInfo.name`).
    pub agents: Option<&'a BTreeSet<String>>,
    pub panics: Option<&'a BTreeMap<(String, u32), u64>>,
}

fn capped(n: u64) -> u64 {
    n.min(MAX_COUNT)
}

fn count(value: Option<&Value>) -> u64 {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as u64)
        .unwrap_or(0)
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        "linux" => "linux",
        "windows" => "windows",
        _ => OTHER,
    }
}

fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => OTHER,
    }
}

/// Le rapport d'un jour, tel qu'il est envoyé. Fonction pure.
pub fn build_payload(input: &DayInputs) -> Value {
    let mut buckets: BTreeMap<String, Calls> = BTreeMap::new();
    for (server, calls) in input.servers.into_iter().flatten() {
        let bucket = buckets.entry(bucket_of(server)).or_default();
        bucket.calls += calls.calls;
        bucket.errors += calls.errors;
        bucket.cache_hits += calls.cache_hits;
        bucket.blocked += calls.blocked;
        bucket.duration_ms += calls.duration_ms;
    }
    let servers: Map<String, Value> = buckets
        .into_iter()
        .map(|(name, c)| {
            let avg = c.duration_ms.checked_div(c.calls).unwrap_or(0);
            (
                name,
                json!({
                    "calls": capped(c.calls),
                    "errors": capped(c.errors),
                    "cached": capped(c.cache_hits),
                    "denied": capped(c.blocked),
                    "avgMs": capped(avg),
                }),
            )
        })
        .collect();

    let client_calls: u64 = input
        .client_day
        .and_then(|day| day.get("servers"))
        .and_then(Value::as_object)
        .map(|servers| {
            servers
                .values()
                .map(|usage| count(usage.get("calls")))
                .fold(0u64, u64::saturating_add)
        })
        .unwrap_or(0);
    let conversations = count(input.client_day.and_then(|day| day.get("conversations")));

    let mut payload = json!({
        "schema": SCHEMA,
        "id": input.id,
        "day": input.day,
        "version": env!("CARGO_PKG_VERSION"),
        "os": os_name(),
        "arch": arch_name(),
        "enabledServers": capped(input.enabled_servers),
        "servers": servers,
        "client": {"calls": capped(client_calls), "bootstrapCalls": capped(conversations)},
    });

    let clients: BTreeSet<&str> = input
        .agents
        .into_iter()
        .flatten()
        .map(|name| client_app(name))
        .collect();
    if !clients.is_empty() {
        payload["clients"] = json!(clients);
    }

    if let Some(panics) = input.panics.filter(|p| !p.is_empty()) {
        let mut entries: Vec<(&(String, u32), &u64)> = panics.iter().collect();
        entries.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        payload["panics"] = entries
            .into_iter()
            .take(MAX_PANIC_ENTRIES)
            .map(|((file, line), n)| json!({"file": file, "line": line, "count": capped(*n)}))
            .collect();
    }
    payload
}

fn keys_within(value: &Value, allowed: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|fields| fields.keys().all(|key| allowed.contains(&key.as_str())))
}

/// Dernière vérification avant l'envoi : aucune clé hors des listes permises, aucun nom de
/// serveur hors des marques publiques, aucune application hors de `CLIENT_APPS`.
pub fn conforms(payload: &Value) -> bool {
    keys_within(payload, PAYLOAD_KEYS)
        && payload["servers"].as_object().is_some_and(|servers| {
            servers.iter().all(|(bucket, counts)| {
                (bucket == OTHER || brand_names().contains(bucket))
                    && keys_within(counts, BUCKET_KEYS)
            })
        })
        && keys_within(&payload["client"], CLIENT_KEYS)
        && payload.get("clients").is_none_or(|apps| {
            apps.as_array().is_some_and(|apps| {
                apps.iter()
                    .all(|app| app.as_str().is_some_and(|app| CLIENT_APPS.contains(&app)))
            })
        })
        && payload.get("panics").is_none_or(|panics| {
            panics
                .as_array()
                .is_some_and(|entries| entries.iter().all(|e| keys_within(e, PANIC_KEYS)))
        })
}

/// Serveurs actifs de `config.json`, comptés dans le fichier brut.
fn enabled_servers() -> u64 {
    let Ok(Some(config)) = crate::config::read_raw(&crate::config::dedicated_config_path()) else {
        return 0;
    };
    config
        .get("mcpServers")
        .or_else(|| config.get("servers"))
        .and_then(Value::as_object)
        .map(|servers| {
            servers
                .iter()
                .filter(|(name, server)| {
                    !name.starts_with('_') && server.get("disabled") != Some(&json!(true))
                })
                .count() as u64
        })
        .unwrap_or(0)
}

/// Rapports des jours donnés, dans l'ordre. Une seule lecture du journal d'audit : à appeler
/// hors du fil des requêtes (`spawn_blocking`).
fn reports_for(dir: &Path, id: &str, days: &[String]) -> Vec<(String, Value)> {
    let (calls, agents) = crate::stats::calls_and_agents_by_day(dir);
    let client: Value = fs::read_to_string(dir.join(CLIENT_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let panics = read_panics(dir);
    let enabled = enabled_servers();
    days.iter()
        .map(|day| {
            let payload = build_payload(&DayInputs {
                id,
                day,
                enabled_servers: enabled,
                servers: calls.get(day),
                client_day: client.get("byDay").and_then(|days| days.get(day)),
                agents: agents.get(day),
                panics: panics.get(day),
            });
            (day.clone(), payload)
        })
        .collect()
}

/// Identifiant montré dans l'aperçu tant qu'aucun n'existe.
const PREVIEW_ID: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Le prochain rapport : le plus ancien jour en attente, ou hier s'il n'y en a aucun.
pub struct Preview {
    pub state: Result<(), Off>,
    pub endpoint: Result<String, String>,
    pub notice: Option<u64>,
    pub pending: Vec<String>,
    pub payload: Option<Value>,
}

impl Preview {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.state.is_ok(),
            "offReason": self.state.err().map(Off::reason),
            "endpoint": self.endpoint.as_ref().ok(),
            "endpointError": self.endpoint.as_ref().err(),
            "noticeAt": self.notice.map(|at| crate::audit::iso_utc(at, 0)),
            "firstSendAfter": self.notice.map(|at| crate::audit::iso_utc(at + NOTICE_DELAY_SECS, 0)),
            "pendingDays": self.pending,
            "payload": self.payload,
        })
    }
}

/// Lecture seule : aucun fichier n'est créé, pas même l'identifiant (sans lui, l'aperçu montre
/// un identifiant de remplacement ; le vrai n'est créé qu'au premier envoi). Lit le journal :
/// hors du fil des requêtes.
pub fn preview() -> Preview {
    preview_in(
        &crate::instance::hub_dir(),
        state(),
        endpoint(|key| std::env::var(key).ok()),
        unix_now(),
    )
}

fn preview_in(
    dir: &Path,
    state: Result<(), Off>,
    endpoint: Result<String, String>,
    now: u64,
) -> Preview {
    let notice = notice_time(dir);
    let pending = notice
        .map(|at| pending_days(now, at, read_state(dir).sent_through.as_deref()))
        .unwrap_or_default();
    let day = pending
        .first()
        .cloned()
        .unwrap_or_else(|| day_of(now.saturating_sub(DAY_SECS)));
    let id = read_id(dir).unwrap_or_else(|| PREVIEW_ID.to_string());
    let payload = reports_for(dir, &id, &[day]).pop().map(|(_, p)| p);
    Preview {
        state,
        endpoint,
        notice,
        pending,
        payload,
    }
}

// ---------------------------------------------------------------------------
// Envoi
// ---------------------------------------------------------------------------

enum SendError {
    /// Gardé pour une prochaine passe (réseau, 429, 5xx).
    Retry(String),
    /// Refusé par le serveur : le même rapport le serait encore.
    Rejected(String),
}

async fn post(url: &str, body: Vec<u8>) -> Result<(), SendError> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("McpHub/{}", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| SendError::Retry("HTTP client unavailable".into()))?;
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            SendError::Retry(if e.is_timeout() {
                "timeout".into()
            } else {
                "network error".into()
            })
        })?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else if status.as_u16() == 429 || status.is_server_error() {
        Err(SendError::Retry(format!("HTTP {}", status.as_u16())))
    } else {
        Err(SendError::Rejected(format!("HTTP {}", status.as_u16())))
    }
}

/// Coupé : les jours jusqu'à aujourd'hui ne seront jamais envoyés, même rallumé plus tard.
fn skip_while_off(dir: &Path, now: u64) {
    if notice_time(dir).is_some() {
        if let Err(e) = mark_through(dir, &day_of(now)) {
            eprintln!("[McpHub][TELEMETRY] state not saved: {}", e);
        }
    }
}

/// Une passe : jours en attente envoyés du plus ancien au plus récent, arrêt au premier échec.
async fn run_cycle() {
    let dir = crate::instance::hub_dir();
    let now = unix_now();
    if state().is_err() {
        skip_while_off(&dir, now);
        return;
    }
    let Some(notice) = ensure_notice(&dir, now) else {
        return;
    };
    if !is_due(now, notice) {
        return;
    }
    let pending = pending_days(now, notice, read_state(&dir).sent_through.as_deref());
    if pending.is_empty() {
        return;
    }
    let url = match endpoint(|key| std::env::var(key).ok()) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("[McpHub][TELEMETRY] not sent: {}", e);
            return;
        }
    };
    let blocking_dir = dir.clone();
    let reports = tokio::task::spawn_blocking(move || {
        ensure_id(&blocking_dir).map(|id| reports_for(&blocking_dir, &id, &pending))
    })
    .await;
    let Ok(Some(reports)) = reports else {
        return;
    };
    for (day, payload) in reports {
        // Relu juste avant chaque envoi : un réglage changé entre-temps est respecté.
        if state().is_err() {
            return;
        }
        let body = payload.to_string().into_bytes();
        if body.len() > MAX_BODY_BYTES || !conforms(&payload) {
            eprintln!("[McpHub][TELEMETRY] report for {} malformed, dropped", day);
        } else {
            match post(&url, body).await {
                Ok(()) => {}
                Err(SendError::Retry(reason)) => {
                    eprintln!(
                        "[McpHub][TELEMETRY] report for {} not sent ({}), retried later",
                        day, reason
                    );
                    return;
                }
                Err(SendError::Rejected(reason)) => {
                    eprintln!(
                        "[McpHub][TELEMETRY] report for {} refused ({}), dropped",
                        day, reason
                    );
                }
            }
        }
        if let Err(e) = mark_through(&dir, &day) {
            eprintln!("[McpHub][TELEMETRY] state not saved: {}", e);
            return;
        }
    }
}

/// Tâche de fond de `McpHub serve` : premier essai après 10 minutes, puis toutes les 6 heures.
/// Rien au démarrage à part l'avis (un petit fichier) : aucune lecture du journal.
pub fn spawn_daemon_task() {
    if dev_build() || crate::instance::current().name.is_some() {
        return;
    }
    let dir = crate::instance::hub_dir();
    match state() {
        Ok(()) => {
            ensure_notice(&dir, unix_now());
        }
        Err(_) => skip_while_off(&dir, unix_now()),
    }
    tokio::spawn(async {
        tokio::time::sleep(FIRST_ATTEMPT).await;
        loop {
            run_cycle().await;
            tokio::time::sleep(INTERVAL).await;
        }
    });
}

// ---------------------------------------------------------------------------
// Ligne de commande
// ---------------------------------------------------------------------------

fn print_usage() {
    eprintln!(
        "Usage: McpHub telemetry [status|show|on|off|reset-id]\n  status    whether anonymous usage reports are sent, and why\n  show      print the exact JSON of the next report\n  on, off   turn reports on or off (settings.telemetry in config.json)\n  reset-id  replace the random telemetry id with a new one\nDetails: PRIVACY.md"
    );
}

fn set_enabled(on: bool) -> i32 {
    let path = crate::config::dedicated_config_path();
    let written = crate::config::update_raw_guarded(&path, None, |config| {
        // La ligne de commande vaut la page : c'est la personne à son terminal.
        crate::settings::apply(config, &json!({"telemetry": on}), true)
            .map(|changed| ((), !changed.is_empty()))
            .map_err(|refusal| refusal.message)
    });
    match written {
        Ok(done) => {
            println!(
                "Anonymous usage reports {} in {}{}",
                if on { "on" } else { "off" },
                path.display(),
                done.backup
                    .map(|b| format!(" (backup: {})", b.display()))
                    .unwrap_or_default()
            );
            if let Err(off) = state() {
                if on {
                    println!("Still off here: {}", off.reason());
                }
            }
            0
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

fn print_status() {
    let preview_dir = crate::instance::hub_dir();
    match state() {
        Ok(()) => println!("Anonymous usage reports: on"),
        Err(off) => println!("Anonymous usage reports: off ({})", off.reason()),
    }
    match endpoint(|key| std::env::var(key).ok()) {
        Ok(url) => println!("Endpoint: {}", url),
        Err(e) => println!("Endpoint: {}", e),
    }
    match notice_time(&preview_dir) {
        Some(at) => {
            println!("Notice shown: {}", crate::audit::iso_utc(at, 0));
            println!(
                "Nothing sent before: {}",
                crate::audit::iso_utc(at + NOTICE_DELAY_SECS, 0)
            );
            let pending = pending_days(
                unix_now(),
                at,
                read_state(&preview_dir).sent_through.as_deref(),
            );
            println!(
                "Days waiting: {}",
                if pending.is_empty() {
                    "none".to_string()
                } else {
                    pending.join(", ")
                }
            );
        }
        None => println!("Notice: not shown yet (the daemon shows it at its next start)"),
    }
    println!(
        "Id: {}",
        if read_id(&preview_dir).is_some() {
            "random, in telemetry-id (McpHub telemetry reset-id replaces it)"
        } else {
            "not created yet"
        }
    );
    println!("See the next report: McpHub telemetry show. Details: PRIVACY.md");
}

/// `McpHub telemetry [status|show|on|off|reset-id]`.
pub fn run_cli(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("status") => {
            print_status();
            0
        }
        Some("show") => {
            let preview = preview();
            match preview.state {
                Ok(()) => eprintln!("Next report (sent as one line of JSON):"),
                Err(off) => eprintln!(
                    "Reports are off ({}): this is what would be sent if they were on.",
                    off.reason()
                ),
            }
            match preview.payload {
                Some(payload) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&payload).unwrap_or_default()
                    );
                    0
                }
                None => {
                    eprintln!("No random id could be created: nothing would be sent.");
                    1
                }
            }
        }
        Some("on") => set_enabled(true),
        Some("off") => set_enabled(false),
        Some("reset-id") => match write_new_id(&crate::instance::hub_dir()) {
            Some(_) => {
                println!("New random telemetry id written to telemetry-id.");
                0
            }
            None => {
                eprintln!("No random id could be created.");
                1
            }
        },
        Some("help") | Some("--help") | Some("-h") => {
            print_usage();
            0
        }
        Some(_) => {
            print_usage();
            2
        }
    }
}

/// Une ligne pour `McpHub doctor`.
pub fn doctor_line() -> String {
    let dir: PathBuf = crate::instance::hub_dir();
    match state() {
        Ok(()) => {
            let when = match notice_time(&dir) {
                Some(at) if is_due(unix_now(), at) => "daily reports due".to_string(),
                Some(at) => format!(
                    "first report after {}",
                    crate::audit::iso_utc(at + NOTICE_DELAY_SECS, 0)
                ),
                None => "notice shown at the next daemon start, first report 24 hours later".into(),
            };
            format!(
                "anonymous usage reports on ({}); McpHub telemetry off to stop, McpHub telemetry show to see one",
                when
            )
        }
        Err(off) => format!("anonymous usage reports off: {}", off.reason()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mcphub-telemetry-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn calls(n: u64, ms: u64) -> Calls {
        Calls {
            calls: n,
            errors: 1,
            cache_hits: 2,
            blocked: 3,
            duration_ms: ms,
        }
    }

    #[test]
    fn l_apercu_ne_cree_jamais_l_identifiant() {
        let dir = temp("apercu");
        let preview = preview_in(&dir, Ok(()), Ok("https://x".into()), 1_800_000_000);
        assert!(
            !dir.join(ID_FILE).exists(),
            "aperçu sans effet sur le disque"
        );
        assert_eq!(preview.payload.expect("rapport montré")["id"], PREVIEW_ID);
        // Un identifiant existant est celui montré.
        let id = write_new_id(&dir).expect("identifiant");
        let preview = preview_in(&dir, Ok(()), Ok("https://x".into()), 1_800_000_000);
        assert_eq!(preview.payload.expect("rapport montré")["id"], id.as_str());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn la_liste_des_marques_vient_de_brands_js() {
        let names = brand_names();
        assert!(names.len() > 50, "{}", names.len());
        for name in ["github", "stripe", "supabase", "memorypilot"] {
            assert!(names.contains(name), "{}", name);
        }
        assert!(names.iter().all(|n| *n == n.to_ascii_lowercase()));
        assert!(brands_from("not the generated file").is_empty());
    }

    #[test]
    fn le_recepteur_accepte_exactement_les_memes_marques() {
        // telemetry-worker/src/brands.ts est généré depuis static/brands.js
        // (`node telemetry-worker/scripts/brands.mjs`) : une marque en plus ou en moins d'un
        // côté ferait refuser des rapports, ou laisserait passer un nom privé.
        let generated = include_str!("../telemetry-worker/src/brands.ts");
        let list = generated
            .split_once("new Set([")
            .and_then(|(_, rest)| rest.split_once("])"))
            .map(|(list, _)| list)
            .expect("brands.ts : liste introuvable");
        let worker: BTreeSet<String> = list
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| serde_json::from_str::<String>(item).expect(item))
            .collect();
        assert_eq!(&worker, brand_names());
    }

    #[test]
    fn le_rapport_ne_contient_que_les_cles_permises() {
        let servers = BTreeMap::from([
            ("GitHub".to_string(), calls(10, 1000)),
            ("stripe@client-a".to_string(), calls(4, 40)),
            ("my-private-crm".to_string(), calls(2, 10)),
            ("acme-internal".to_string(), calls(3, 30)),
        ]);
        let client_day = json!({"conversations": 4, "servers": {
            "github": {"calls": 6, "tokens": 900, "rawTokens": 2000},
            "my-private-crm": {"calls": 1.0, "tokens": 5, "rawTokens": 5},
        }, "secret": "x"});
        let agents = BTreeSet::from([
            "claude-code".to_string(),
            "Cursor".to_string(),
            "my-own-agent".to_string(),
        ]);
        let panics = BTreeMap::from([(("src/proxy.rs".to_string(), 12u32), 2u64)]);
        let id = "a".repeat(64);
        let payload = build_payload(&DayInputs {
            id: &id,
            day: "2026-12-03",
            enabled_servers: 9,
            servers: Some(&servers),
            client_day: Some(&client_day),
            agents: Some(&agents),
            panics: Some(&panics),
        });
        assert!(conforms(&payload), "{}", payload);
        // La vérification refuse bien une clé, un serveur ou une application de trop.
        for (pointer, extra) in [
            ("", "hostname"),
            ("/servers/github", "args"),
            ("/client", "prompt"),
            ("/panics/0", "message"),
        ] {
            let mut altered = payload.clone();
            altered.pointer_mut(pointer).unwrap()[extra] = json!("x");
            assert!(!conforms(&altered), "{} {}", pointer, extra);
        }
        let mut altered = payload.clone();
        altered["servers"]["my-private-crm"] = json!({"calls": 1});
        assert!(!conforms(&altered));
        let mut altered = payload.clone();
        altered["clients"] = json!(["my-own-agent"]);
        assert!(!conforms(&altered));
        // Aucune chaîne venue de la machine : ni nom privé, ni tenant.
        let text = payload.to_string();
        for private in [
            "my-private-crm",
            "acme",
            "client-a",
            "my-own-agent",
            "secret",
        ] {
            assert!(!text.contains(private), "{} in {}", private, text);
        }
        assert_eq!(
            payload["servers"]["github"],
            json!({"calls": 10, "errors": 1, "cached": 2, "denied": 3, "avgMs": 100})
        );
        assert_eq!(payload["servers"]["stripe"]["calls"], 4);
        assert_eq!(payload["client"], json!({"calls": 7, "bootstrapCalls": 4}));
        assert_eq!(
            payload["clients"],
            json!(["claude-code", "cursor", "other"])
        );
        assert_eq!(payload["schema"], 1);
        assert_eq!(payload["enabledServers"], 9);
    }

    #[test]
    fn les_serveurs_hors_marques_vont_dans_other() {
        let servers = BTreeMap::from([
            ("my-private-crm".to_string(), calls(2, 100)),
            ("acme-internal".to_string(), calls(8, 0)),
        ]);
        let payload = build_payload(&DayInputs {
            id: "x",
            day: "2026-12-03",
            servers: Some(&servers),
            ..Default::default()
        });
        assert_eq!(
            payload["servers"],
            json!({"other": {"calls": 10, "errors": 2, "cached": 4, "denied": 6, "avgMs": 10}})
        );
        assert!(payload.get("clients").is_none());
        assert!(payload.get("panics").is_none());
        assert_eq!(bucket_of("GitHub@tenant-x"), "github");
        assert_eq!(bucket_of("github-enterprise-of-acme"), OTHER);
        assert_eq!(bucket_of(""), OTHER);
    }

    #[test]
    fn chaque_facon_de_couper_coupe() {
        assert_eq!(decide(Ok(None), no_env, false, false), Ok(()));
        assert_eq!(decide(Ok(Some(true)), no_env, false, false), Ok(()));
        assert_eq!(
            decide(Ok(Some(false)), no_env, false, false),
            Err(Off::Setting)
        );
        assert_eq!(
            decide(Err(()), no_env, false, false),
            Err(Off::ConfigUnreadable)
        );
        assert_eq!(decide(Ok(None), no_env, true, false), Err(Off::DevBuild));
        assert_eq!(
            decide(Ok(None), no_env, false, true),
            Err(Off::NamedInstance)
        );
        for value in ["0", "false", "OFF", " False "] {
            let env = |key: &str| (key == "MCPHUB_TELEMETRY").then(|| value.to_string());
            assert_eq!(
                decide(Ok(None), env, false, false),
                Err(Off::EnvVar),
                "{}",
                value
            );
        }
        let env = |key: &str| (key == "MCPHUB_TELEMETRY").then(|| "1".to_string());
        assert_eq!(decide(Ok(None), env, false, false), Ok(()));
        for value in ["1", "true", "yes"] {
            let env = |key: &str| (key == "DO_NOT_TRACK").then(|| value.to_string());
            assert_eq!(decide(Ok(None), env, false, false), Err(Off::DoNotTrack));
        }
        for value in ["", "0"] {
            let env = |key: &str| (key == "DO_NOT_TRACK").then(|| value.to_string());
            assert_eq!(decide(Ok(None), env, false, false), Ok(()), "{:?}", value);
        }
        // Le réglage allumé ne l'emporte jamais sur une variable qui coupe.
        let env = |key: &str| (key == "DO_NOT_TRACK").then(|| "1".to_string());
        assert_eq!(
            decide(Ok(Some(true)), env, false, false),
            Err(Off::DoNotTrack)
        );
    }

    #[test]
    fn l_adresse_d_envoi_est_en_https() {
        assert_eq!(endpoint(no_env).unwrap(), DEFAULT_URL);
        let env = |_: &str| Some("http://example.test/v1".to_string());
        assert!(endpoint(env).is_err());
        let env = |_: &str| Some("https://example.test/v1".to_string());
        assert_eq!(endpoint(env).unwrap(), "https://example.test/v1");
    }

    // 2026-12-04T12:00:00Z
    const NOW: u64 = 1_796_385_600;

    #[test]
    fn rien_n_est_du_avant_24_heures_apres_l_avis() {
        assert_eq!(day_of(NOW), "2026-12-04");
        let notice = NOW - 3600;
        assert!(!is_due(NOW, notice));
        assert!(!is_due(notice + NOTICE_DELAY_SECS - 1, notice));
        assert!(is_due(notice + NOTICE_DELAY_SECS, notice));
        // Le jour de l'avis n'est jamais rapporté, ni aujourd'hui (pas complet).
        assert!(pending_days(NOW, notice, None).is_empty());
        let later = notice + 2 * DAY_SECS;
        assert_eq!(pending_days(later, notice, None), ["2026-12-05"]);
    }

    #[test]
    fn au_plus_sept_jours_en_attente() {
        let notice = NOW - 30 * DAY_SECS;
        let pending = pending_days(NOW, notice, None);
        assert_eq!(pending.len(), MAX_PENDING_DAYS);
        assert_eq!(pending.first().unwrap(), "2026-11-27");
        assert_eq!(pending.last().unwrap(), "2026-12-03");
        // Un jour déjà envoyé n'est plus en attente.
        assert_eq!(
            pending_days(NOW, notice, Some("2026-12-01")),
            ["2026-12-02", "2026-12-03"]
        );
        assert!(pending_days(NOW, notice, Some("2026-12-04")).is_empty());
    }

    #[test]
    fn l_etat_ne_recule_jamais() {
        let dir = temp("state");
        mark_through(&dir, "2026-12-03").unwrap();
        mark_through(&dir, "2026-12-01").unwrap();
        assert_eq!(read_state(&dir).sent_through.as_deref(), Some("2026-12-03"));
        fs::write(dir.join(STATE_FILE), r#"{"sentThrough":"../x"}"#).unwrap();
        assert!(read_state(&dir).sent_through.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn l_identifiant_est_aleatoire_et_se_remplace() {
        let dir = temp("id");
        let first = ensure_id(&dir).unwrap();
        assert!(valid_id(&first));
        assert_eq!(ensure_id(&dir).unwrap(), first);
        let second = write_new_id(&dir).unwrap();
        assert_ne!(first, second);
        assert_eq!(read_id(&dir).unwrap(), second);
        fs::write(dir.join(ID_FILE), "not-an-id").unwrap();
        assert!(read_id(&dir).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn l_avis_est_ecrit_une_seule_fois() {
        let dir = temp("notice");
        assert_eq!(ensure_notice(&dir, NOW), Some(NOW));
        assert_eq!(ensure_notice(&dir, NOW + 50), Some(NOW));
        assert_eq!(notice_time(&dir), Some(NOW));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn un_plantage_ne_garde_que_son_emplacement() {
        assert_eq!(sanitize_location("src/proxy.rs").unwrap(), "src/proxy.rs");
        assert_eq!(
            sanitize_location(
                "/Users/alice/.cargo/registry/src/index.crates.io-6f17d22bba15001f/tokio-1.40.0/src/runtime/mod.rs"
            )
            .unwrap(),
            "tokio-1.40.0/src/runtime/mod.rs"
        );
        assert_eq!(
            sanitize_location(
                "/rustc/90b35a6239c3d8bdabc530a6a0816f7ff89a0aaf/library/core/src/option.rs"
            )
            .unwrap(),
            "library/core/src/option.rs"
        );
        assert_eq!(
            sanitize_location("/Users/alice/secret-project/main.rs").unwrap(),
            "main.rs"
        );
        assert_eq!(
            sanitize_location(r"C:\Users\bob\x\lib.rs").unwrap(),
            "lib.rs"
        );
        assert!(sanitize_location("../../etc/passwd").is_none());
        assert!(sanitize_location("src/a b.rs").is_none());

        let dir = temp("panics");
        for _ in 0..(MAX_PANIC_LINES + 5) {
            record_panic(&dir, "2026-12-03", "src/proxy.rs", 7);
        }
        record_panic(&dir, "2026-12-03", "/Users/alice/private/x.rs", 9);
        let text = fs::read_to_string(dir.join(PANICS_FILE)).unwrap();
        assert_eq!(text.lines().count(), MAX_PANIC_LINES);
        assert!(!text.contains("alice"));
        let panics = read_panics(&dir);
        assert_eq!(
            panics["2026-12-03"][&("src/proxy.rs".to_string(), 7)],
            (MAX_PANIC_LINES - 1) as u64
        );
        assert_eq!(panics["2026-12-03"][&("x.rs".to_string(), 9)], 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn les_applications_sont_ramenees_a_la_liste() {
        for (name, app) in [
            ("claude-code", "claude-code"),
            ("Claude Code", "claude-code"),
            ("claude-ai", "claude-desktop"),
            ("cursor-vscode", "cursor"),
            ("Visual Studio Code", "vscode"),
            ("codex-mcp-client", "codex"),
            ("windsurf-client", "windsurf"),
            ("zed", "zed"),
            ("authorized-agent", OTHER),
            ("my-agent", OTHER),
        ] {
            assert_eq!(client_app(name), app, "{}", name);
        }
    }

    #[test]
    fn un_rapport_complet_tient_dans_la_limite() {
        let servers: BTreeMap<String, Calls> = brand_names()
            .iter()
            .map(|name| (name.clone(), calls(MAX_COUNT * 2, u64::MAX / 4)))
            .chain([("private".to_string(), calls(1, 1))])
            .collect();
        let agents: BTreeSet<String> = CLIENT_APPS.iter().map(|a| a.to_string()).collect();
        let panics: BTreeMap<(String, u32), u64> = (0..50)
            .map(|i| ((format!("src/{}/{}.rs", "a".repeat(100), i), i), 1))
            .collect();
        let id = "f".repeat(64);
        let payload = build_payload(&DayInputs {
            id: &id,
            day: "2026-12-03",
            enabled_servers: u64::MAX,
            servers: Some(&servers),
            agents: Some(&agents),
            panics: Some(&panics),
            ..Default::default()
        });
        assert!(payload.to_string().len() <= MAX_BODY_BYTES);
        assert_eq!(
            payload["panics"].as_array().unwrap().len(),
            MAX_PANIC_ENTRIES
        );
        assert_eq!(payload["enabledServers"], MAX_COUNT);
        assert_eq!(payload["servers"]["github"]["calls"], MAX_COUNT);
    }
}
