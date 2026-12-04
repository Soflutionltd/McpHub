//! Statistiques d'usage par jour et par serveur, pour l'onglet Statistiques du tableau de bord.
//!
//! Deux sources, lues à la demande, aucune écriture pendant un appel d'outil :
//! - le journal d'audit (`audit.jsonl` et ses fichiers tournés) : une ligne datée par appel,
//!   écrite par tous les processus McpHub. On en tire appels, erreurs, réponses servies par le
//!   cache, appels refusés et durée, par jour (UTC) et par serveur ;
//! - `client-usage-stats.json`, tenu par le client : les jetons qu'un résultat a coûté au
//!   contexte de l'agent après réduction, ceux qu'il aurait coûté sans elle, et le nombre de
//!   conversations, par jour.
//!
//! Le journal tourne (60 Mo par défaut) : ce qu'on en a lu est gardé dans `usage-daily.json`,
//! pour que l'historique survive à la rotation. Le journal fait foi pour chaque jour qu'il
//! couvre entièrement (tous ceux après son plus ancien jour) ; un jour plus ancien vient de ce
//! qui est noté ; son plus ancien jour, coupé par la rotation, prend le plus grand des deux.
//! Seule une rotation qui jette des lignes avant qu'une lecture les ait vues fait perdre des
//! appels : la page lit les statistiques à chaque ouverture.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Jours gardés dans `usage-daily.json`, comme dans le fichier du client.
const DAYS_KEPT: usize = 400;
const ROLLUP_FILE: &str = "usage-daily.json";
pub(crate) const CLIENT_FILE: &str = "client-usage-stats.json";
const AUDIT_FILE: &str = "audit.jsonl";
/// Borne haute des fichiers tournés cherchés (`settings.audit.keepFiles` va jusqu'à 50).
const MAX_ROTATED: usize = 50;

/// Ce que le journal d'audit dit d'un serveur sur un jour.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Calls {
    /// Appels envoyés au serveur, réussis ou non.
    pub calls: u64,
    pub errors: u64,
    #[serde(rename = "cacheHits")]
    pub cache_hits: u64,
    pub blocked: u64,
    #[serde(rename = "durationMs")]
    pub duration_ms: u64,
}

impl Calls {
    fn max(self, other: Calls) -> Calls {
        Calls {
            calls: self.calls.max(other.calls),
            errors: self.errors.max(other.errors),
            cache_hits: self.cache_hits.max(other.cache_hits),
            blocked: self.blocked.max(other.blocked),
            duration_ms: self.duration_ms.max(other.duration_ms),
        }
    }
}

/// Jour (`AAAA-MM-JJ`, UTC) puis serveur.
pub type Days = BTreeMap<String, BTreeMap<String, Calls>>;

/// Jour puis applications des agents (`clientInfo.name`) vues ce jour-là dans le journal.
pub type Agents = BTreeMap<String, BTreeSet<String>>;

#[derive(Deserialize)]
struct AuditLine {
    ts: String,
    server: String,
    status: String,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    agent: Option<String>,
}

pub(crate) fn is_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
}

fn add_audit_file(path: &Path, days: &mut Days, mut agents: Option<&mut Agents>) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        // Une ligne coupée ou étrangère n'arrête pas la lecture.
        let Ok(entry) = serde_json::from_str::<AuditLine>(&line) else {
            continue;
        };
        let Some(day) = entry.ts.get(..10).filter(|day| is_day(day)) else {
            continue;
        };
        if entry.server.is_empty() {
            continue;
        }
        if let (Some(agents), Some(agent)) = (agents.as_deref_mut(), &entry.agent) {
            agents
                .entry(day.to_string())
                .or_default()
                .insert(agent.clone());
        }
        let counts = days
            .entry(day.to_string())
            .or_default()
            .entry(entry.server)
            .or_default();
        match entry.status.as_str() {
            // Une erreur rendue par l'outil (`tool_error`), un appel parti sans réponse
            // (`unknown_outcome`) ou jamais parti (`not_executed`) sont des appels en erreur.
            "ok" | "error" | "tool_error" | "unknown_outcome" | "not_executed" => {
                counts.calls += 1;
                counts.duration_ms += entry.duration_ms.unwrap_or(0);
                if entry.status != "ok" {
                    counts.errors += 1;
                }
            }
            // Mis de côté pour être lu plus tard : un appel, sans durée ni issue connues ici.
            "deferred" => counts.calls += 1,
            "cache_hit" => counts.cache_hits += 1,
            "blocked" => counts.blocked += 1,
            // "pending" : en attente de confirmation, l'appel écrit sa ligne s'il part.
            _ => {}
        }
    }
}

pub(crate) fn audit_files(hub_dir: &Path) -> Vec<PathBuf> {
    let live = hub_dir.join(AUDIT_FILE);
    let mut files: Vec<PathBuf> = (1..=MAX_ROTATED)
        .map(|n| live.with_extension(format!("{}.jsonl", n)))
        .filter(|path| path.is_file())
        .collect();
    files.push(live);
    files
}

/// Ce que le journal d'audit encore sur le disque montre.
fn from_audit(hub_dir: &Path) -> Days {
    let mut days = Days::new();
    for file in audit_files(hub_dir) {
        add_audit_file(&file, &mut days, None);
    }
    days
}

#[derive(Default, Serialize, Deserialize)]
struct Rollup {
    #[serde(default)]
    days: Days,
}

fn read_rollup(path: &Path) -> Days {
    let mut days = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Rollup>(&text).ok())
        .map(|rollup| rollup.days)
        .unwrap_or_default();
    // Un fichier édité à la main n'apporte que des jours bien formés.
    days.retain(|day, _| is_day(day));
    days
}

/// Taille et date de modification des fichiers du journal : le journal relu seulement quand
/// l'un d'eux a changé.
type AuditStamp = Vec<(PathBuf, u64, Option<std::time::SystemTime>)>;
static AUDIT_CACHE: std::sync::Mutex<Option<(AuditStamp, Days)>> = std::sync::Mutex::new(None);

fn audit_cached(hub_dir: &Path) -> Days {
    let stamp: AuditStamp = audit_files(hub_dir)
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok()?;
            Some((path, meta.len(), meta.modified().ok()))
        })
        .collect();
    let mut cache = AUDIT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((known, days)) = cache.as_ref() {
        if *known == stamp {
            return days.clone();
        }
    }
    let days = from_audit(hub_dir);
    *cache = Some((stamp, days.clone()));
    days
}

/// Les appels par jour : ce qui est déjà noté, complété par le journal. Réécrit
/// `usage-daily.json` quand le journal a apporté du neuf.
pub fn calls_by_day(hub_dir: &Path) -> Days {
    let logged = if cfg!(test) {
        from_audit(hub_dir)
    } else {
        audit_cached(hub_dir)
    };
    merge_logged(hub_dir, logged)
}

/// Comme `calls_by_day`, avec les applications des agents par jour, en une seule lecture du
/// journal : pour le rapport d'usage quotidien (`telemetry.rs`), hors du chemin des appels.
pub fn calls_and_agents_by_day(hub_dir: &Path) -> (Days, Agents) {
    let mut logged = Days::new();
    let mut agents = Agents::new();
    for file in audit_files(hub_dir) {
        add_audit_file(&file, &mut logged, Some(&mut agents));
    }
    (merge_logged(hub_dir, logged), agents)
}

/// Ce qui est noté dans `usage-daily.json`, complété par ce que le journal montre.
fn merge_logged(hub_dir: &Path, logged: Days) -> Days {
    let path = hub_dir.join(ROLLUP_FILE);
    let saved = read_rollup(&path);
    let mut days = saved.clone();
    let oldest = logged.keys().next().cloned();
    for (day, servers) in logged {
        if Some(&day) == oldest.as_ref() {
            // Coupé par la rotation : le journal peut n'en montrer qu'une partie.
            let known = days.entry(day).or_default();
            for (server, counts) in servers {
                let entry = known.entry(server).or_default();
                *entry = entry.max(counts);
            }
        } else {
            days.insert(day, servers);
        }
    }
    while days.len() > DAYS_KEPT {
        days.pop_first();
    }
    if days != saved {
        let written = serde_json::to_value(Rollup { days: days.clone() })
            .map_err(|e| e.to_string())
            .and_then(|json| crate::config::write_raw_atomic(&path, &json));
        if let Err(e) = written {
            eprintln!("[McpHub][WARN] {} non ecrit : {}", ROLLUP_FILE, e);
        }
    }
    days
}

/// Un nombre du fichier du client : jamais négatif, jamais NaN.
fn count(value: Option<&Value>) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(0.0)
}

/// Le rapport de l'onglet Statistiques : pour chaque jour, les serveurs (appels du journal,
/// jetons du client) et le nombre de conversations. Les sommes, les périodes et l'argent sont
/// calculés par la page, qui connaît le prix choisi.
pub fn report(hub_dir: &Path, audit_enabled: bool) -> Value {
    let calls = calls_by_day(hub_dir);
    let client: Value = std::fs::read_to_string(hub_dir.join(CLIENT_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let client_days = client.get("byDay").and_then(Value::as_object);

    let mut days: BTreeMap<String, Value> = BTreeMap::new();
    for (day, servers) in &calls {
        let servers: serde_json::Map<String, Value> = servers
            .iter()
            .map(|(server, counts)| (server.clone(), json!(counts)))
            .collect();
        days.insert(day.clone(), json!({"conversations": 0, "servers": servers}));
    }
    for (day, entry) in client_days.into_iter().flatten() {
        if !is_day(day) {
            continue;
        }
        let target = days
            .entry(day.clone())
            .or_insert_with(|| json!({"conversations": 0, "servers": {}}));
        target["conversations"] = json!(count(entry.get("conversations")) as u64);
        let Some(servers) = entry.get("servers").and_then(Value::as_object) else {
            continue;
        };
        for (server, usage) in servers {
            // Le client note le nom que l'agent a écrit, le journal celui de la configuration :
            // même serveur à la casse près.
            let name = target["servers"]
                .as_object()
                .and_then(|known| {
                    known
                        .keys()
                        .find(|known| known.eq_ignore_ascii_case(server))
                        .cloned()
                })
                .unwrap_or_else(|| server.clone());
            let slot = &mut target["servers"][name.as_str()];
            if slot.is_null() {
                *slot = json!({});
            }
            let tokens = count(usage.get("tokens")) + count(slot.get("tokens"));
            let raw = count(usage.get("rawTokens")) + count(slot.get("rawTokens"));
            let measured = count(usage.get("calls")) + count(slot.get("measuredCalls"));
            slot["tokens"] = json!(tokens.round() as u64);
            slot["rawTokens"] = json!(raw.max(tokens).round() as u64);
            slot["measuredCalls"] = json!(measured as u64);
        }
    }
    json!({
        "days": days,
        "firstDay": days.keys().next(),
        "tokensSince": client_days.and_then(|days| days.keys().filter(|d| is_day(d)).min()),
        "auditEnabled": audit_enabled,
        "tokenMethod": "4 UTF-8 bytes per token for text, pixels for images: an estimate, likely 15% to 50% under the real count on Claude models",
        "today": crate::audit::iso_utc_now().get(..10),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mcphub-stats-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn line(ts: &str, server: &str, status: &str, ms: u64) -> String {
        format!(
            r#"{{"ts":"{}","server":"{}","tool":"t","mode":"m","decision":"allow","policy":"p","status":"{}","duration_ms":{}}}"#,
            ts, server, status, ms
        )
    }

    #[test]
    fn le_journal_donne_les_appels_par_jour_et_par_serveur() {
        let dir = temp("audit");
        let live = [
            line("2026-12-02T10:00:00.000Z", "notes", "ok", 100),
            line("2026-12-02T11:00:00.000Z", "notes", "error", 50),
            line("2026-12-02T11:00:01.000Z", "notes", "cache_hit", 0),
            line("2026-12-02T11:00:02.000Z", "notes", "blocked", 0),
            line("2026-12-02T11:00:03.000Z", "notes", "pending", 0),
            line("2026-12-02T11:00:04.000Z", "notes", "tool_error", 20),
            line("2026-12-02T11:00:05.000Z", "notes", "unknown_outcome", 30),
            line("2026-12-02T11:00:06.000Z", "notes", "not_executed", 0),
            line("2026-12-02T11:00:07.000Z", "notes", "deferred", 9000),
            "{ not json".to_string(),
            line("not-a-date", "notes", "ok", 1),
            line("2026-12-03T00:00:00.000Z", "tracker", "ok", 7),
        ]
        .join("\n");
        std::fs::write(dir.join("audit.jsonl"), live).unwrap();
        std::fs::write(
            dir.join("audit.1.jsonl"),
            line("2026-12-01T09:00:00.000Z", "notes", "ok", 10),
        )
        .unwrap();

        let days = calls_by_day(&dir);
        assert_eq!(
            days.keys().collect::<Vec<_>>(),
            ["2026-12-01", "2026-12-02", "2026-12-03"]
        );
        assert_eq!(
            days["2026-12-02"]["notes"],
            Calls {
                calls: 6,
                errors: 4,
                cache_hits: 1,
                blocked: 1,
                duration_ms: 200
            }
        );
        assert_eq!(days["2026-12-03"]["tracker"].calls, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn les_applications_des_agents_sont_lues_dans_la_meme_passe() {
        let dir = temp("agents");
        let with_agent = |ts: &str, agent: &str| {
            format!(
                r#"{{"ts":"{}","server":"notes","tool":"t","mode":"m","decision":"allow","policy":"p","status":"ok","duration_ms":5,"agent":"{}"}}"#,
                ts, agent
            )
        };
        std::fs::write(
            dir.join("audit.jsonl"),
            [
                with_agent("2026-12-02T10:00:00.000Z", "cursor"),
                with_agent("2026-12-02T11:00:00.000Z", "claude-code"),
                line("2026-12-02T12:00:00.000Z", "notes", "ok", 5),
                with_agent("2026-12-03T10:00:00.000Z", "cursor"),
            ]
            .join("\n"),
        )
        .unwrap();
        let (days, agents) = calls_and_agents_by_day(&dir);
        assert_eq!(days["2026-12-02"]["notes"].calls, 3);
        assert_eq!(
            agents["2026-12-02"].iter().collect::<Vec<_>>(),
            ["claude-code", "cursor"]
        );
        assert_eq!(agents["2026-12-03"].len(), 1);
        // Mêmes appels que la lecture de l'onglet Statistiques.
        assert_eq!(calls_by_day(&dir), days);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn un_jour_note_survit_a_la_rotation_du_journal() {
        let dir = temp("rollup");
        std::fs::write(
            dir.join("audit.jsonl"),
            [
                line("2026-12-01T09:00:00.000Z", "notes", "ok", 10),
                line("2026-12-01T09:01:00.000Z", "notes", "ok", 10),
            ]
            .join("\n"),
        )
        .unwrap();
        assert_eq!(calls_by_day(&dir)["2026-12-01"]["notes"].calls, 2);
        let saved = std::fs::read_to_string(dir.join(ROLLUP_FILE)).unwrap();

        // Sans rien de neuf, le fichier n'est pas réécrit.
        calls_by_day(&dir);
        assert_eq!(
            std::fs::read_to_string(dir.join(ROLLUP_FILE)).unwrap(),
            saved
        );

        // Le journal a tourné : il ne montre plus qu'un appel du 1er, et le 2 en entier.
        std::fs::write(
            dir.join("audit.jsonl"),
            [
                line("2026-12-01T09:01:00.000Z", "notes", "ok", 10),
                line("2026-12-02T09:00:00.000Z", "notes", "ok", 10),
            ]
            .join("\n"),
        )
        .unwrap();
        let days = calls_by_day(&dir);
        assert_eq!(days["2026-12-01"]["notes"].calls, 2);
        assert_eq!(days["2026-12-02"]["notes"].calls, 1);

        // Le 2 continue après la rotation : le journal, qui le couvre en entier, fait foi.
        std::fs::write(
            dir.join("audit.jsonl"),
            [
                line("2026-12-01T09:01:00.000Z", "notes", "ok", 10),
                line("2026-12-02T09:00:00.000Z", "notes", "ok", 10),
                line("2026-12-02T10:00:00.000Z", "notes", "ok", 10),
            ]
            .join("\n"),
        )
        .unwrap();
        assert_eq!(calls_by_day(&dir)["2026-12-02"]["notes"].calls, 2);

        // Les anciennes lignes sont parties : le 1er reste tel que noté.
        std::fs::write(
            dir.join("audit.jsonl"),
            line("2026-12-03T09:00:00.000Z", "notes", "ok", 10),
        )
        .unwrap();
        let days = calls_by_day(&dir);
        assert_eq!(days["2026-12-01"]["notes"].calls, 2);
        assert_eq!(days["2026-12-02"]["notes"].calls, 2);
        assert_eq!(days["2026-12-03"]["notes"].calls, 1);

        // Un jour mal formé écrit à la main est ignoré.
        std::fs::write(
            dir.join(ROLLUP_FILE),
            r#"{"days":{"\"><img>":{"x":{"calls":1}},"2026-11-30":{"x":{"calls":4}}}}"#,
        )
        .unwrap();
        let days = calls_by_day(&dir);
        assert!(days.keys().all(|day| is_day(day)));
        assert_eq!(days["2026-11-30"]["x"].calls, 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn le_rapport_reunit_appels_et_jetons() {
        let dir = temp("report");
        std::fs::write(
            dir.join("audit.jsonl"),
            line("2026-12-02T10:00:00.000Z", "Notes", "ok", 100),
        )
        .unwrap();
        std::fs::write(
            dir.join(CLIENT_FILE),
            r#"{"byDay":{
                "2026-12-02":{"conversations":3,"servers":{
                    "notes":{"calls":1,"tokens":120.5,"rawTokens":900},
                    "mcphub_run":{"calls":2,"tokens":40,"rawTokens":10}
                }},
                "bad-day":{"conversations":9,"servers":{}}
            }}"#,
        )
        .unwrap();
        let report = report(&dir, true);
        let day = &report["days"]["2026-12-02"];
        assert_eq!(day["conversations"], 3);
        // Même serveur à la casse près : une seule ligne, sous le nom de la configuration.
        assert_eq!(
            day["servers"]["Notes"],
            json!({"calls": 1, "errors": 0, "cacheHits": 0, "blocked": 0, "durationMs": 100,
                "tokens": 121, "rawTokens": 900, "measuredCalls": 1})
        );
        assert!(day["servers"].get("notes").is_none());
        // Le brut n'est jamais sous le livré.
        assert_eq!(day["servers"]["mcphub_run"]["rawTokens"], 40);
        assert!(report["days"].get("bad-day").is_none());
        assert_eq!(report["tokensSince"], "2026-12-02");
        assert_eq!(report["auditEnabled"], true);

        // Sans aucun fichier : un rapport vide, pas une erreur.
        let empty = temp("empty");
        let report = super::report(&empty, false);
        assert_eq!(report["days"], json!({}));
        assert!(report["firstDay"].is_null());
        std::fs::remove_dir_all(empty).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
