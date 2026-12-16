//! Les « agents » : les règles, skills et plugins de l'utilisateur, branchés dans ses outils.
//!
//! Repris de MemoryPilot. Tant que le dossier source est à son ancien emplacement
//! (`~/.MemoryPilot/agents`), MemoryPilot tourne encore dessus : `.manifest.json`,
//! `catalog.json`, les fichiers d'état et les journaux gardent son format et ses chemins. Même
//! entrée, même sortie : sinon les deux outils se déferaient l'un l'autre. `agents move`
//! l'emmène dans le dossier du hub, où McpHub s'en occupe seul.
//!
//! - [`sync`] : brancher le dossier dans les outils, le resynchroniser, le débrancher ;
//! - [`skills`] : lire les skills du dossier (liste, contenu, fichiers) ;
//! - [`vendor`] : skills de tiers (`vendor/`), ajout et mise à jour après relecture ;
//! - [`plugins`] : plugins entiers (`plugins/`), place de marché Claude Code, mise à jour ;
//! - [`catalog`] : `catalog.json`, tout ce que le dossier fournit et où c'est déployé ;
//! - [`cost`] : ce que règles et skills coûtent au début de chaque conversation (estimation) ;
//! - [`auto_update`] : mises à jour sans relecture (délai, contrôle, liste de confiance),
//!   état, compte rendu et retour arrière ;
//! - [`enforced`] : réglages imposés aux clients (`enforced.json`), dont les outils refusés à
//!   Claude Code ;
//! - [`enforced_codex`] : ceux de Codex, serveurs MCP, outils et plugins coupés dans son
//!   `config.toml` ;
//! - [`profiles`] : « project skills », les skills réduits à leur nom dans les projets où ils
//!   ne servent pas (`profiles.json`), et [`skill_overrides`], la clé `skillOverrides` du
//!   fichier de réglages local d'un projet ;
//! - [`layout`] : chemins du dossier, des fichiers d'état et des journaux ;
//! - `link` : poser et retirer un lien, symbolique ou jonction de dossier sous Windows ;
//! - [`relocate`] : déménager le dossier de l'ancien emplacement vers celui du hub ;
//! - [`manage`] : ce que le tableau de bord lit et demande (état, contenu, commandes `--json`).
//!
//! La ligne de commande `McpHub agents ...` ([`run_cli`]) n'est qu'un appelant de ces fonctions.

pub mod auto_update;
pub mod catalog;
pub mod cost;
pub mod coverage;
pub mod enforced;
pub mod enforced_codex;
pub mod executable;
pub mod layout;
mod link;
pub mod manage;
pub mod plugin_servers;
pub mod plugins;
pub mod profiles;
pub mod relay;
pub mod relocate;
pub mod skill_overrides;
pub mod skills;
pub mod subagents;
pub mod sync;
pub mod vendor;

pub use layout::agents_dir;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Délai laissé au propriétaire d'un verrou tout juste créé pour y écrire son pid.
const LOCK_PID_GRACE_SECS: u64 = 5;

// ─── Heure locale ────────────────────────────────────────────────────────

/// Année, mois, jour, heure, minute, seconde.
type Fields = (i64, u32, u32, u32, u32, u32);

fn unix_secs(at: SystemTime) -> i64 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

/// Champs d'une date en temps universel (algorithme « civil from days »).
fn utc_fields(secs: i64) -> Fields {
    let days = secs.div_euclid(86_400);
    let in_day = secs.rem_euclid(86_400);
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (
        year,
        month as u32,
        day as u32,
        (in_day / 3_600) as u32,
        (in_day % 3_600 / 60) as u32,
        (in_day % 60) as u32,
    )
}

/// Champs d'une date dans le fuseau de la machine, comme MemoryPilot les écrit. Si le système
/// ne sait pas convertir l'instant, ce sont ceux du temps universel.
#[cfg(unix)]
fn local_fields(secs: i64) -> Fields {
    let instant = secs as libc::time_t;
    // SAFETY : `tm` est une structure C faite d'entiers et d'un pointeur, pour laquelle des
    // zéros sont une valeur valide ; `localtime_r` n'écrit que dans celle qu'on lui passe.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let converted = unsafe { libc::localtime_r(&instant, &mut tm) };
    if converted.is_null() {
        return utc_fields(secs);
    }
    (
        i64::from(tm.tm_year) + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    )
}

/// Hors Unix, les dates sont en temps universel.
#[cfg(not(unix))]
fn local_fields(secs: i64) -> Fields {
    utc_fields(secs)
}

/// `AAAA-MM-JJ` d'un instant, en heure locale.
pub(crate) fn local_date(at: SystemTime) -> String {
    let (year, month, day, ..) = local_fields(unix_secs(at));
    format!("{:04}-{:02}-{:02}", year, month, day)
}

/// `AAAAMMJJ-HHMMSS` de maintenant, en heure locale : suffixe des copies gardées.
pub(crate) fn backup_stamp() -> String {
    let (year, month, day, hour, minute, second) = local_fields(unix_secs(SystemTime::now()));
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        year, month, day, hour, minute, second
    )
}

/// `AAAA-MM-JJ HH:MM:SS` de maintenant, en heure locale : début d'une ligne de journal.
pub(crate) fn log_stamp() -> String {
    let (year, month, day, hour, minute, second) = local_fields(unix_secs(SystemTime::now()));
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        year, month, day, hour, minute, second
    )
}

// ─── Verrou des mises à jour ─────────────────────────────────────────────

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    // SAFETY : le signal 0 n'envoie rien, il demande seulement si le processus existe.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    true
}

fn age_secs(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(modified.elapsed().map(|d| d.as_secs()).unwrap_or(0))
}

/// Verrou d'une passe de mise à jour, partagé avec MemoryPilot (même fichier, même contenu) :
/// le fichier porte le pid de son propriétaire.
struct UpdatesLock(PathBuf);

impl UpdatesLock {
    /// Même nom que chez MemoryPilot : `ingest-<32 premiers chiffres du SHA-256 de la clé>.lock`.
    fn file_name(key: &str) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(key.as_bytes());
        let name: String = digest
            .iter()
            .take(16)
            .map(|byte| format!("{:02x}", byte))
            .collect();
        format!("ingest-{}.lock", name)
    }

    fn path(key: &str) -> Option<PathBuf> {
        let path = layout::path(layout::Area::State, &Self::file_name(key))?;
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        Some(path)
    }

    /// Le verrou des fichiers d'état rangés sous `root`, sans rien créer.
    fn path_under(root: &Path, key: &str) -> PathBuf {
        layout::path_in(root, layout::Area::State, &Self::file_name(key))
    }

    /// Une passe vivante tient-elle le verrou `path` ?
    fn held(path: &Path) -> bool {
        let owner = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok());
        match owner {
            Some(pid) => process_alive(pid),
            // Créé, pid pas encore écrit : son propriétaire démarre.
            None => age_secs(path).is_some_and(|age| age < LOCK_PID_GRACE_SECS),
        }
    }

    /// Le verrou, ou `None` tout de suite quand une passe vivante le tient. Une passe qui
    /// s'est terminée ou a été tuée sans le rendre est remplacée aussitôt ; une passe longue
    /// n'est jamais prise pour morte.
    fn try_acquire_at(path: PathBuf) -> Option<UpdatesLock> {
        use std::io::Write;
        for _ in 0..2 {
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                let _ = write!(file, "{}", std::process::id());
                return Some(UpdatesLock(path));
            }
            if Self::held(&path) {
                return None;
            }
            let _ = std::fs::remove_file(&path);
        }
        None
    }
}

impl Drop for UpdatesLock {
    fn drop(&mut self) {
        // Un verrou repris par une autre passe n'est plus à nous : on ne le supprime pas.
        let owner = std::fs::read_to_string(&self.0)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok());
        if owner.is_none_or(|pid| pid == std::process::id()) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Exécute `action` (une passe de mise à jour ou un retour arrière des skills et plugins de
/// tiers) seule : les deux réécrivent le même état. Code 1 si une passe est déjà en cours.
pub fn alone_on_updates(action: impl FnOnce() -> i32) -> i32 {
    try_alone_on_updates(action).unwrap_or_else(|| {
        println!("An update run is in progress: try again in a moment.");
        1
    })
}

/// Une passe de mise à jour ou un déménagement du dossier (`agents move`) tient-il le verrou
/// de l'emplacement courant ? Sans rien créer.
pub fn updates_locked() -> bool {
    layout::root().is_some_and(|root| {
        UpdatesLock::held(&UpdatesLock::path_under(&root, auto_update::LOCK_KEY))
    })
}

/// Comme `alone_on_updates`, sans rien écrire : `None` quand une passe est déjà en cours.
pub fn try_alone_on_updates(action: impl FnOnce() -> i32) -> Option<i32> {
    let _lock = UpdatesLock::path(auto_update::LOCK_KEY).and_then(UpdatesLock::try_acquire_at)?;
    Some(action())
}

// ─── Ligne de commande ───────────────────────────────────────────────────

fn print_usage() {
    eprintln!(
        "Usage: McpHub agents <command>

  setup [--tools claude,cursor,...] [--dry-run]   Create the agents folder (your rules and skills) and wire it into your tools
  list-tools                                      List the tools detected on this machine
  sync                                            Wire new skills, regenerate rule copies (no write when nothing changed, never fails)
  cost                                            Estimate what your rules and skills cost at the start of every conversation
  uninstall [--tools ...] [--dry-run]             Unwire what setup added; your rules and skills stay
  add-skill <owner/repo[@skill]> [--skill NAME] [--path DIR] [--branch B] [--apply]
                                                  Fetch a third-party skill into agents/vendor for review; --apply installs the copy just reviewed
  update-skills [NAME] [--apply]                  Show the upstream diff of vendor skills; --apply installs the reviewed copies
  update-plugins [NAME] [--apply]                 Show the upstream diff of vendor plugins; --apply installs the reviewed copy
  auto-update                                     Update the adopted third-party skills and plugins without review (delay, safety check)
  rollback-update NAME                            Put the previous copy of a vendor skill or plugin back
  move [--dry-run]                                Move ~/.MemoryPilot/agents into the McpHub folder and rewire your tools to it
  enforced [list]                                 List the settings McpHub enforces in your tools (enforced.json) and where each one stands
  enforced add-deny <rule>                        Deny a tool to Claude Code (permissions.deny of its user settings), for instance mcp__server
  enforced remove-deny <rule>                     Stop enforcing a deny rule; McpHub removes it from Claude Code if it added it
  enforced add-codex server <id>                  Disable an MCP server in Codex (mcp_servers.<id>.enabled = false in its config.toml)
  enforced add-codex tool <server> <tool>         Disable one tool of an MCP server in Codex (mcp_servers.<server>.disabled_tools)
  enforced add-codex plugin <name@marketplace>    Disable a plugin in Codex (plugins.\"<name@marketplace>\".enabled = false)
  enforced remove-codex server|tool|plugin ...    Stop enforcing it; McpHub puts back what was there if it changed it
  profiles [list]                                 List your skill families (profiles.json), the known projects and what each one keeps fully listed
  profiles show <folder>                          Show the families a folder activates, and the skills reduced to their name there
  profiles apply [<folder>] [--dry-run]           Write skillOverrides \"name-only\" entries in .claude/settings.local.json of every known project, or of one folder
  profiles clear [<folder>]                       Remove the entries McpHub wrote, everywhere or in one folder
  import-subagents                                Import unmanaged subagents from ~/.cursor/agents and ~/.claude/agents into subagents/ and sync

  The agents folder is MCPHUB_AGENTS_DIR, else <McpHub folder>/agents, else ~/.MemoryPilot/agents when
  only that one exists.

  setup, sync, cost, uninstall, import-subagents, add-skill, update-skills, update-plugins, auto-update, rollback-update, move, enforced and profiles take --json: one
  JSON document on standard output instead of text (with --apply, update-skills and update-plugins then
  need a NAME)"
    );
}

/// `McpHub agents <commande> [options]` : `args` commence à la commande. Rend le code de sortie.
pub fn run_cli(args: &[String]) -> i32 {
    let rest = args.get(1..).unwrap_or_default();
    if rest.iter().any(|arg| arg == "--json") {
        let json_args: Vec<String> = rest
            .iter()
            .filter(|arg| *arg != "--json")
            .cloned()
            .collect();
        if let Some(code) = args
            .first()
            .and_then(|command| manage::run_json(command, &json_args))
        {
            return code;
        }
    }
    match args.first().map(String::as_str) {
        Some("plugin-hook") => relay::cli(rest),
        Some("setup") => sync::setup_agents(rest),
        Some("list-tools") => sync::list_tools(),
        Some("sync") => {
            sync::sync_agents();
            0
        }
        Some("uninstall") => sync::uninstall_agents(rest),
        Some("cost") => cost::cost_cli(false),
        Some("add-skill") => vendor::add_skill(rest),
        Some("update-skills") => vendor::update_skills(rest),
        Some("update-plugins") => plugins::update_plugins(rest),
        Some("auto-update") => alone_on_updates(auto_update::run_once),
        Some("rollback-update") => alone_on_updates(|| auto_update::rollback_cli(rest)),
        Some("move") => relocate::move_cli(rest),
        Some("enforced") => manage::enforced_cli(rest),
        Some("profiles") => profiles::profiles_cli(rest, false),
        Some("import-subagents") => {
            let Some(agents) = agents_dir() else {
                eprintln!("Cannot find home directory.");
                return 1;
            };
            let Some(home) = dirs::home_dir() else {
                eprintln!("Cannot find home directory.");
                return 1;
            };
            let claude = std::env::var("CLAUDE_CONFIG_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            match subagents::import_existing(&agents, &home, &claude) {
                Ok(outcome) => {
                    if outcome.imported.is_empty() {
                        println!(
                            "No unmanaged subagents found in ~/.cursor/agents or ~/.claude/agents."
                        );
                    } else {
                        println!(
                            "Imported {} subagent(s): {}",
                            outcome.imported.len(),
                            outcome.imported.join(", ")
                        );
                        if sync::is_set_up() {
                            sync::sync_agents();
                        }
                    }
                    0
                }
                Err(error) => {
                    eprintln!("Error: {}", error);
                    1
                }
            }
        }
        Some("help") | Some("--help") | Some("-h") => {
            print_usage();
            0
        }
        _ => {
            print_usage();
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_verrou_n_est_tenu_que_par_un_proprietaire_vivant() {
        let path =
            std::env::temp_dir().join(format!("mcphub-agents-lock-{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let lock = UpdatesLock::try_acquire_at(path.clone()).expect("verrou libre");
        assert_eq!(
            std::fs::read_to_string(&path).expect("pid"),
            std::process::id().to_string()
        );
        assert!(
            UpdatesLock::try_acquire_at(path.clone()).is_none(),
            "tenu par ce processus vivant"
        );
        drop(lock);
        assert!(!path.exists(), "rendu à la fin");

        // Un propriétaire terminé sans rendre le verrou (process::exit, kill).
        std::fs::write(&path, u32::MAX.to_string()).expect("propriétaire mort");
        let lock = UpdatesLock::try_acquire_at(path.clone())
            .expect("le verrou d'un propriétaire mort est repris aussitôt");

        // Repris entre-temps par une autre passe : ce n'est plus à nous de le supprimer.
        std::fs::write(&path, "1").expect("autre propriétaire");
        drop(lock);
        assert!(path.exists(), "le verrou d'un autre est laissé en place");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn les_dates_suivent_le_calendrier() {
        assert_eq!(utc_fields(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_fields(951_782_399), (2000, 2, 28, 23, 59, 59));
        assert_eq!(utc_fields(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(utc_fields(1_795_996_805), (2026, 11, 30, 0, 0, 5));
        assert_eq!(utc_fields(-1), (1969, 12, 31, 23, 59, 59));
        let stamp = backup_stamp();
        assert_eq!(stamp.len(), 15, "{}", stamp);
        assert_eq!(stamp.as_bytes()[8], b'-');
        assert_eq!(log_stamp().len(), 19);
        assert_eq!(local_date(SystemTime::now()).len(), 10);
    }
}
