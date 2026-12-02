//! Où vivent les fichiers d'état, de réglage et de journal des agents.
//!
//! Le dossier source reste `~/.MemoryPilot/agents`, et MemoryPilot tourne encore sur le même
//! dossier : ces fichiers gardent donc exactement ses chemins, sous la racine de MemoryPilot.
//!
//! ```text
//! state/     agents-updates.json, agents-updates-report.json, le verrou des mises à jour
//! config/    agents-updates.json (réglages)
//! logs/      agents-sync.log, agents-updates.log
//! ```
//!
//! Comme chez MemoryPilot, un fichier resté à la racine (disposition d'avant sa migration) est
//! lu à son ancien chemin tant que le nouveau n'existe pas.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    State,
    Config,
    Logs,
}

impl Area {
    pub fn folder(self) -> &'static str {
        match self {
            Area::State => "state",
            Area::Config => "config",
            Area::Logs => "logs",
        }
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
}

/// Dossier `agents`. `MCPHUB_AGENTS_DIR` le remplace (essais, instance isolée), sinon
/// `~/.MemoryPilot/agents`.
pub fn agents_dir() -> Option<PathBuf> {
    match std::env::var("MCPHUB_AGENTS_DIR") {
        Ok(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => dirs::home_dir().map(|home| home.join(".MemoryPilot").join("agents")),
    }
}

/// Racine des fichiers d'état : le parent du dossier `agents` quand `MCPHUB_AGENTS_DIR` le
/// déplace, sinon celle de MemoryPilot (`MEMORYPILOT_HOME`, à défaut `~/.MemoryPilot`).
pub fn root() -> Option<PathBuf> {
    if std::env::var("MCPHUB_AGENTS_DIR").is_ok_and(|dir| !dir.is_empty()) {
        return agents_dir()?.parent().map(Path::to_path_buf);
    }
    env_path("MEMORYPILOT_HOME").or_else(|| dirs::home_dir().map(|home| home.join(".MemoryPilot")))
}

/// Chemin de `name` dans `area` : le nouveau, sauf si seul l'ancien fichier (ou dossier), à
/// la racine, existe encore.
pub fn path_in(root: &Path, area: Area, name: &str) -> PathBuf {
    let new = root.join(area.folder()).join(name);
    let legacy = root.join(name);
    let exists = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    if !exists(&new) && exists(&legacy) && !is_link(&legacy) {
        return legacy;
    }
    new
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn path(area: Area, name: &str) -> Option<PathBuf> {
    root().map(|root| path_in(&root, area, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRoot(PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_root() -> TempRoot {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mcphub-agents-layout-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        TempRoot(dir)
    }

    #[test]
    fn nouveau_chemin_sauf_si_seul_l_ancien_existe() {
        let root = temp_root();
        let r = &root.0;
        assert_eq!(
            path_in(r, Area::Config, "agents-updates.json"),
            r.join("config/agents-updates.json")
        );
        std::fs::write(r.join("agents-sync.log"), "t").unwrap();
        assert_eq!(
            path_in(r, Area::Logs, "agents-sync.log"),
            r.join("agents-sync.log"),
            "pas encore migré"
        );
        std::fs::create_dir_all(r.join("logs")).unwrap();
        std::fs::rename(r.join("agents-sync.log"), r.join("logs/agents-sync.log")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(r.join("logs/agents-sync.log"), r.join("agents-sync.log"))
            .unwrap();
        assert_eq!(
            path_in(r, Area::Logs, "agents-sync.log"),
            r.join("logs/agents-sync.log"),
            "migré, l'ancien chemin est un lien"
        );
    }
}
