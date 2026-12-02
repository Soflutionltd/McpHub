//! Où vivent le dossier `agents` et ses fichiers d'état, de réglage et de journal.
//!
//! Le dossier est, dans l'ordre : `MCPHUB_AGENTS_DIR` ; `<dossier du hub>/agents` s'il existe ;
//! `~/.MemoryPilot/agents` s'il existe (l'ancien emplacement, que MemoryPilot synchronise
//! encore) ; sinon `<dossier du hub>/agents` (nouvelle installation). `client/skills.js`
//! applique la même règle. `McpHub agents move` passe de l'ancien emplacement au nouveau.
//!
//! Les fichiers d'état suivent le dossier :
//! - dans le hub, sous `<dossier du hub>/agents-state/`, à part de `config.json` et des
//!   journaux du hub ;
//! - à l'ancien emplacement, sous la racine de MemoryPilot, à ses chemins exacts : il tourne
//!   sur le même dossier ;
//! - avec `MCPHUB_AGENTS_DIR`, à côté du dossier désigné.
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

/// Nom du dossier d'état des agents dans le dossier du hub.
const HUB_STATE_DIR: &str = "agents-state";

/// D'où vient le dossier `agents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// Désigné par `MCPHUB_AGENTS_DIR` (essais, instance isolée).
    Custom,
    /// `<dossier du hub>/agents` : McpHub seul s'en occupe.
    Hub,
    /// `~/.MemoryPilot/agents` : MemoryPilot le synchronise encore.
    Legacy,
}

/// Les emplacements possibles, lus une fois dans l'environnement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Places {
    /// `MCPHUB_AGENTS_DIR`, s'il est fixé.
    pub custom: Option<PathBuf>,
    /// Dossier du hub (`MCPHUB_HOME`, sinon celui de l'instance).
    pub hub_dir: PathBuf,
    /// `~/.MemoryPilot/agents`, quand le dossier personnel est connu.
    pub legacy_agents: Option<PathBuf>,
    /// Racine de MemoryPilot (`MEMORYPILOT_HOME`, à défaut `~/.MemoryPilot`).
    pub legacy_root: Option<PathBuf>,
}

impl Places {
    pub fn from_env() -> Places {
        let home = dirs::home_dir();
        Places {
            custom: env_path("MCPHUB_AGENTS_DIR"),
            hub_dir: crate::instance::hub_dir(),
            legacy_agents: home
                .as_ref()
                .map(|home| home.join(".MemoryPilot").join("agents")),
            legacy_root: env_path("MEMORYPILOT_HOME")
                .or_else(|| home.map(|home| home.join(".MemoryPilot"))),
        }
    }

    pub fn hub_agents(&self) -> PathBuf {
        self.hub_dir.join("agents")
    }

    /// Racine des fichiers d'état quand le dossier est celui du hub.
    pub fn hub_root(&self) -> PathBuf {
        self.hub_dir.join(HUB_STATE_DIR)
    }

    pub fn location(&self) -> Location {
        if self.custom.is_some() {
            Location::Custom
        } else if self.hub_agents().is_dir() {
            Location::Hub
        } else if self.legacy_agents.as_ref().is_some_and(|dir| dir.is_dir()) {
            Location::Legacy
        } else {
            Location::Hub
        }
    }

    pub fn agents_dir(&self) -> Option<PathBuf> {
        match self.location() {
            Location::Custom => self.custom.clone(),
            Location::Hub => Some(self.hub_agents()),
            Location::Legacy => self.legacy_agents.clone(),
        }
    }

    /// Racine des fichiers d'état : celle qui va avec le dossier.
    pub fn root(&self) -> Option<PathBuf> {
        match self.location() {
            Location::Custom => self.custom.as_ref()?.parent().map(Path::to_path_buf),
            Location::Hub => Some(self.hub_root()),
            Location::Legacy => self.legacy_root.clone(),
        }
    }
}

/// D'où vient le dossier `agents` en ce moment.
pub fn location() -> Location {
    Places::from_env().location()
}

/// Dossier `agents` (voir l'ordre en tête de module).
pub fn agents_dir() -> Option<PathBuf> {
    Places::from_env().agents_dir()
}

/// Racine des fichiers d'état du dossier `agents` courant.
pub fn root() -> Option<PathBuf> {
    Places::from_env().root()
}

/// `~/...` pour un chemin du dossier personnel, sinon le chemin entier : la forme écrite
/// dans les fichiers générés.
pub fn shown(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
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
    fn le_dossier_du_hub_passe_avant_l_ancien_emplacement() {
        let root = temp_root();
        let r = &root.0;
        let mut places = Places {
            custom: None,
            hub_dir: r.join("hub"),
            legacy_agents: Some(r.join("mp/agents")),
            legacy_root: Some(r.join("mp")),
        };
        // Rien n'existe : nouvelle installation, dans le dossier du hub.
        assert_eq!(places.location(), Location::Hub);
        assert_eq!(places.agents_dir(), Some(r.join("hub/agents")));
        assert_eq!(places.root(), Some(r.join("hub/agents-state")));
        // Seul l'ancien existe : lui, avec son état sous la racine de MemoryPilot.
        std::fs::create_dir_all(r.join("mp/agents")).unwrap();
        assert_eq!(places.location(), Location::Legacy);
        assert_eq!(places.agents_dir(), Some(r.join("mp/agents")));
        assert_eq!(places.root(), Some(r.join("mp")));
        // Les deux existent (après `agents move`, la souche reste à l'ancien chemin).
        std::fs::create_dir_all(r.join("hub/agents")).unwrap();
        assert_eq!(places.location(), Location::Hub);
        assert_eq!(places.agents_dir(), Some(r.join("hub/agents")));
        assert_eq!(places.root(), Some(r.join("hub/agents-state")));
        // La variable passe avant tout, son état à côté du dossier qu'elle désigne.
        places.custom = Some(r.join("elsewhere/agents"));
        assert_eq!(places.location(), Location::Custom);
        assert_eq!(places.agents_dir(), Some(r.join("elsewhere/agents")));
        assert_eq!(places.root(), Some(r.join("elsewhere")));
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
