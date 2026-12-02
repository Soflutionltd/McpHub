//! `McpHub agents move [--dry-run] [--json]` : le dossier `agents` quitte
//! `~/.MemoryPilot/agents` pour `<dossier du hub>/agents`.
//!
//! Dans l'ordre : le dossier est renommé (jamais copié : sur un autre volume, rien n'est
//! fait) ; les fichiers d'état des agents (`agents-*` de `state/`, `config/` et `logs/`, rien
//! d'autre de MemoryPilot) vont sous `<dossier du hub>/agents-state/` ; une souche reste à
//! l'ancien chemin ; les outils du manifeste sont recâblés (`sync::retarget`).
//!
//! La souche est un vrai dossier qui ne contient que des liens `skills`, `vendor`, `plugins`
//! et `rules` vers les nouveaux, et une note. Les sessions d'agent déjà ouvertes gardent ainsi
//! l'import de leurs règles et leurs skills. Sans `.manifest.json`, la synchronisation de
//! MemoryPilot n'y trouve plus rien à faire.
//!
//! Relançable : quand le dossier est déjà en place et qu'il ne reste à l'ancien chemin que la
//! souche (ou plus rien, alors que des outils le désignent encore), seuls le reste des
//! fichiers d'état, la souche et le recâblage sont refaits.

use super::layout::{self, Area};
use super::sync;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const STUB_LINKS: [&str; 4] = ["skills", "vendor", "plugins", "rules"];
const STUB_NOTE: &str = "README.md";
const MANIFEST_FILE: &str = ".manifest.json";
const STATE_PREFIX: &str = "agents-";
const AREAS: [Area; 3] = [Area::State, Area::Config, Area::Logs];

/// Pourquoi rien n'a été fait.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

fn refuse(code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal {
        code,
        message: message.into(),
    }
}

/// Ce qu'un déménagement a fait, ou ferait avec `dry_run`.
#[derive(Debug, Default, PartialEq)]
pub struct Moved {
    pub dry_run: bool,
    /// Faux quand le dossier était déjà en place : seul le recâblage est refait.
    pub moved: bool,
    pub from: PathBuf,
    pub to: PathBuf,
    pub state_dir: PathBuf,
    /// Fichiers d'état déplacés, relatifs à `state_dir`.
    pub state_files: Vec<String>,
    /// Liens de la souche laissée à l'ancien chemin.
    pub stub: Vec<String>,
    pub done: Vec<String>,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
    /// Ce qui désigne encore l'ancien dossier après le recâblage.
    pub leftovers: Vec<String>,
}

impl Moved {
    pub fn ok(&self) -> bool {
        self.errors.is_empty() && self.leftovers.is_empty()
    }
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

/// Un dossier qui ne tient plus rien à déménager : ni manifeste, ni vrai dossier de règles,
/// de skills ou de plugins (la souche n'en a que les liens).
fn is_stub(dir: &Path) -> bool {
    !dir.join(MANIFEST_FILE).exists()
        && !STUB_LINKS.iter().any(|name| {
            let path = dir.join(name);
            path.exists() && !is_symlink(&path)
        })
}

/// Le volume de `path`, ou de son premier parent qui existe.
#[cfg(unix)]
fn volume(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    path.ancestors()
        .find_map(|dir| std::fs::metadata(dir).ok())
        .map(|meta| meta.dev())
}

#[cfg(unix)]
fn same_volume(from: &Path, to: &Path) -> bool {
    volume(from) == volume(to)
}

#[cfg(not(unix))]
fn same_volume(_from: &Path, _to: &Path) -> bool {
    true
}

#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn make_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "symbolic links are only created on macOS and Linux",
    ))
}

fn stub_note(to: &Path) -> String {
    format!(
        "# Moved\n\nThis folder moved to {} (McpHub agents move).\n\nYour rules, skills and plugins live there now, and McpHub keeps them wired into your tools.\nWhat is left here are links for the agent sessions that were already open: delete this\nfolder once they are closed. Do not run `MemoryPilot --setup-agents` on it.\n",
        to.display()
    )
}

/// Fichiers d'état des agents sous `legacy_root`, en (source, chemin relatif à la racine).
fn state_files(legacy_root: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for area in AREAS {
        for path in entries(&legacy_root.join(area.folder())) {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with(STATE_PREFIX) && !is_symlink(&path) && path.is_file() {
                found.push((path.clone(), format!("{}/{}", area.folder(), name)));
            }
        }
    }
    found
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // La racine de MemoryPilot peut être sur un autre volume que le dossier du hub.
    std::fs::copy(from, to)?;
    std::fs::remove_file(from)
}

/// Les verrous des passes de mise à jour des deux emplacements, tenus le temps du
/// déménagement. `None` quand une passe est en cours. Celui du hub est toujours pris, avant
/// le renommage : dès que le dossier est en place, la synchronisation de fond du démon le
/// verrait, et elle attend que ce verrou soit rendu.
fn take_locks(legacy_root: &Path, hub_root: &Path) -> Option<Vec<super::UpdatesLock>> {
    let key = super::auto_update::LOCK_KEY;
    let mut locks = Vec::new();
    let legacy = super::UpdatesLock::path_under(legacy_root, key);
    // Sans dossier d'état, personne ne peut tenir ce verrou.
    if legacy.parent().is_some_and(Path::is_dir) {
        locks.push(super::UpdatesLock::try_acquire_at(legacy)?);
    }
    let hub = super::UpdatesLock::path_under(hub_root, key);
    if let Some(dir) = hub.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    locks.push(super::UpdatesLock::try_acquire_at(hub)?);
    Some(locks)
}

fn update_running(roots: &[&Path]) -> bool {
    roots.iter().any(|root| {
        super::UpdatesLock::held(&super::UpdatesLock::path_under(
            root,
            super::auto_update::LOCK_KEY,
        ))
    })
}

/// Laisse la souche à `from`. Rend les liens en place.
fn leave_stub(from: &Path, to: &Path, moved: &mut Moved) {
    if let Err(e) = std::fs::create_dir_all(from) {
        moved.errors.push(format!("{}: {}", from.display(), e));
        return;
    }
    for name in STUB_LINKS {
        let target = to.join(name);
        let link = from.join(name);
        if !target.exists() {
            continue;
        }
        if std::fs::read_link(&link).is_ok_and(|current| current == target) {
            moved.stub.push(name.to_string());
        } else if std::fs::symlink_metadata(&link).is_ok() {
            moved
                .skipped
                .push(format!("{} (name already taken)", link.display()));
        } else if let Err(e) = make_symlink(&target, &link) {
            moved.errors.push(format!("{}: {}", link.display(), e));
        } else {
            moved.stub.push(name.to_string());
        }
    }
    let note = from.join(STUB_NOTE);
    let text = stub_note(to);
    if std::fs::read_to_string(&note).ok().as_deref() != Some(text.as_str()) {
        if let Err(e) = std::fs::write(&note, text) {
            moved.errors.push(format!("{}: {}", note.display(), e));
        }
    }
}

/// Le déménagement. Avec `dry_run`, dit ce qui serait fait sans rien écrire.
pub fn run(dry_run: bool) -> Result<Moved, Refusal> {
    let places = layout::Places::from_env();
    if places.custom.is_some() {
        return Err(refuse(
            "conflict",
            "MCPHUB_AGENTS_DIR is set: the agents folder is where it says, there is nothing to move.",
        ));
    }
    let (Some(from), Some(legacy_root)) =
        (places.legacy_agents.clone(), places.legacy_root.clone())
    else {
        return Err(refuse("failed", "Cannot find home directory"));
    };
    let to = places.hub_agents();
    let state_dir = places.hub_root();
    if is_symlink(&from) {
        return Err(refuse(
            "conflict",
            format!(
                "{} is a symbolic link: move the folder it points to yourself, or set MCPHUB_AGENTS_DIR.",
                from.display()
            ),
        ));
    }
    if std::fs::symlink_metadata(&to).is_ok() && (is_symlink(&to) || !to.is_dir()) {
        return Err(refuse(
            "conflict",
            format!("{} exists and is not a folder.", to.display()),
        ));
    }
    let in_place = !entries(&to).is_empty();
    // Un déménagement resté en route (dossier renommé, souche pas encore posée ou supprimée
    // depuis) se reprend : des outils désignent encore l'ancien chemin.
    let interrupted = in_place && !sync::still_pointing_at(&from).is_empty();
    if std::fs::symlink_metadata(&from).is_ok() && !from.is_dir() {
        return Err(refuse(
            "conflict",
            format!("{} exists and is not a folder.", from.display()),
        ));
    }
    if !from.is_dir() && !interrupted {
        return Err(refuse(
            "not_found",
            format!(
                "{} does not exist: there is nothing to move.",
                from.display()
            ),
        ));
    }
    let to_move = from.is_dir() && !is_stub(&from);
    if in_place && to_move {
        return Err(refuse(
            "conflict",
            format!(
                "{} already exists and is not empty, and {} still holds your rules and skills: merge them yourself, nothing was moved.",
                to.display(),
                from.display()
            ),
        ));
    }
    if !in_place && !to_move {
        return Err(refuse(
            "not_found",
            format!(
                "{} holds nothing to move, and {} does not exist yet.",
                from.display(),
                to.display()
            ),
        ));
    }
    if to_move && !same_volume(&from, &to) {
        return Err(refuse(
            "conflict",
            format!(
                "{} and {} are on different volumes: the folder is renamed, never copied. Nothing was moved; set MCPHUB_AGENTS_DIR to keep it where it is.",
                from.display(),
                to.display()
            ),
        ));
    }
    let lock_roots = [legacy_root.as_path(), state_dir.as_path()];
    const BUSY: &str = "An update run is in progress: try again in a moment.";
    let _locks = if dry_run {
        if update_running(&lock_roots) {
            return Err(refuse("busy", BUSY));
        }
        Vec::new()
    } else {
        take_locks(&legacy_root, &state_dir).ok_or_else(|| refuse("busy", BUSY))?
    };

    let mut moved = Moved {
        dry_run,
        moved: to_move,
        from: from.clone(),
        to: to.clone(),
        state_dir: state_dir.clone(),
        ..Moved::default()
    };
    if to_move && !dry_run {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| refuse("failed", format!("{}: {}", parent.display(), e)))?;
        }
        std::fs::rename(&from, &to).map_err(|e| {
            refuse(
                "failed",
                format!(
                    "Cannot move {} to {}: {}. Nothing was moved.",
                    from.display(),
                    to.display(),
                    e
                ),
            )
        })?;
    }
    // La souche d'abord : l'ancien chemin ne reste vide que le temps de ces quelques liens.
    if dry_run {
        let holder = if to_move { &from } else { &to };
        moved.stub = STUB_LINKS
            .into_iter()
            .filter(|name| holder.join(name).exists())
            .map(String::from)
            .collect();
    } else {
        leave_stub(&from, &to, &mut moved);
    }
    for (source, relative) in state_files(&legacy_root) {
        let target = state_dir.join(&relative);
        if target.exists() {
            moved.skipped.push(format!(
                "{} (already in {})",
                source.display(),
                state_dir.display()
            ));
            continue;
        }
        if !dry_run {
            if let Err(e) = move_file(&source, &target) {
                moved.errors.push(format!("{}: {}", source.display(), e));
                continue;
            }
        }
        moved.state_files.push(relative);
    }
    let rewired = sync::retarget(&from, &to, dry_run);
    moved.done.extend(rewired.done);
    moved.skipped.extend(rewired.skipped);
    moved.errors.extend(rewired.errors);
    if !dry_run {
        moved.leftovers = sync::still_pointing_at(&from);
    }
    Ok(moved)
}

fn to_json(moved: &Moved) -> Value {
    json!({
        "ok": moved.ok(),
        "dry_run": moved.dry_run,
        "moved": moved.moved,
        "from": moved.from.display().to_string(),
        "to": moved.to.display().to_string(),
        "state_dir": moved.state_dir.display().to_string(),
        "state_files": moved.state_files,
        "stub": moved.stub,
        "done": moved.done,
        "skipped": moved.skipped,
        "errors": moved.errors,
        "leftovers": moved.leftovers,
    })
}

/// `agents move --json` : le code de sortie et le document.
pub fn move_json(args: &[String]) -> (i32, Value) {
    match run(args.iter().any(|arg| arg == "--dry-run")) {
        Ok(moved) => (i32::from(!moved.ok()), to_json(&moved)),
        Err(refusal) => (1, json!({"error": refusal.message, "code": refusal.code})),
    }
}

/// Point d'entrée de `agents move [--dry-run]`.
pub fn move_cli(args: &[String]) -> i32 {
    let moved = match run(args.iter().any(|arg| arg == "--dry-run")) {
        Ok(moved) => moved,
        Err(refusal) => {
            eprintln!("{}", refusal.message);
            return 1;
        }
    };
    let (from, to) = (layout::shown(&moved.from), layout::shown(&moved.to));
    let would = if moved.dry_run { "would be " } else { "" };
    if moved.dry_run {
        println!("Dry run: nothing written.");
    }
    if moved.moved {
        println!("{}/ {}moved to {}/", from, would, to);
    } else {
        println!("{}/ is already in place: rewiring only.", to);
    }
    println!(
        "State files {}moved to {}/: {}",
        would,
        layout::shown(&moved.state_dir),
        if moved.state_files.is_empty() {
            "none".to_string()
        } else {
            moved.state_files.join(", ")
        }
    );
    println!(
        "Left at {}/ for the sessions already open: links to {} and {}",
        from,
        if moved.stub.is_empty() {
            "nothing".to_string()
        } else {
            moved.stub.join(", ")
        },
        STUB_NOTE
    );
    println!();
    for line in &moved.done {
        println!("  ✓ {}", line);
    }
    for line in &moved.skipped {
        println!("  - skipped: {}", line);
    }
    for line in &moved.errors {
        println!("  ✗ {}", line);
    }
    for line in &moved.leftovers {
        println!("  ✗ still points to {}: {}", from, line);
    }
    if !moved.ok() {
        println!();
        println!("  The folder is in place. Fix what is listed above, then run McpHub agents move again:");
        println!("  it only redoes the rewiring. A link or an import you made yourself is yours to change.");
    }
    i32::from(!moved.ok())
}
