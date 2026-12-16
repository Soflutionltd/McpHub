//! Agent executables are located without starting a shell or sourcing user profiles.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const CLIS: &[(&str, &str, &str)] = &[
    ("claude", "Claude Code", "claude"),
    ("codex", "Codex", "codex"),
    ("cursor", "Cursor", "cursor"),
    ("gemini", "Gemini CLI", "gemini"),
    ("windsurf", "Windsurf", "windsurf"),
    ("opencode", "OpenCode", "opencode"),
    ("copilot", "GitHub Copilot", "copilot"),
    ("cline", "Cline", "cline"),
];

#[derive(Clone)]
pub struct Binary {
    pub path: PathBuf,
    pub real: PathBuf,
    pub source: &'static str,
}

type Cache = HashMap<String, (Instant, Option<Binary>)>;
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

pub fn config_path() -> PathBuf {
    crate::instance::hub_dir().join("agent-executables.json")
}

pub fn overrides() -> Result<Value, String> {
    match std::fs::read(config_path()) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| "Invalid executable configuration".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(error) => Err(format!("Cannot read executable configuration: {error}")),
    }
}

fn cli(id: &str) -> Result<&'static str, String> {
    CLIS.iter()
        .find(|row| row.0 == id)
        .map(|row| row.2)
        .ok_or_else(|| "No supported CLI for this agent".into())
}

fn explicit(id: &str) -> Option<PathBuf> {
    ["MCPHUB", "MEMORYPILOT"]
        .iter()
        .filter_map(|prefix| std::env::var_os(format!("{prefix}_{}_BIN", id.to_ascii_uppercase())))
        .find(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn names(command: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![format!("{command}.exe"), format!("{command}.cmd")]
    } else {
        vec![command.to_owned()]
    }
}

#[cfg(unix)]
fn trusted(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions or side effects.
    let uid = unsafe { libc::geteuid() };
    for (index, parent) in path.ancestors().enumerate() {
        let Ok(meta) = parent.metadata() else {
            return false;
        };
        if meta.uid() != 0 && meta.uid() != uid {
            return false;
        }
        let mode = meta.mode();
        if index == 0 && (!meta.is_file() || mode & 0o111 == 0 || mode & 0o6022 != 0) {
            return false;
        }
        if index > 0 && mode & 0o022 != 0 {
            // Homebrew uses an admin group on macOS. Sticky system temporary
            // directories cannot replace an existing, privately owned child.
            let sticky = meta.uid() == 0 && mode & 0o1000 != 0 && index > 1;
            let admin = cfg!(target_os = "macos") && meta.gid() == 80 && mode & 0o002 == 0;
            if !sticky && !admin {
                return false;
            }
        }
    }
    true
}

#[cfg(not(unix))]
fn trusted(path: &Path) -> bool {
    path.is_file()
        && matches!(
            path.extension()
                .and_then(|v| v.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("exe" | "cmd")
        )
}

fn inspect(path: &Path, home: &Path, source: &'static str) -> Option<Binary> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let real = path.canonicalize().ok()?;
    let root = home.canonicalize().ok()?;
    let system = if cfg!(windows) {
        ["ProgramFiles", "ProgramFiles(x86)", "ProgramData"]
            .iter()
            .filter_map(std::env::var_os)
            .filter_map(|p| PathBuf::from(p).canonicalize().ok())
            .any(|p| real.starts_with(p))
    } else {
        [
            "/usr",
            "/opt",
            "/bin",
            "/Applications",
            "/System/Applications",
            "/snap",
            "/nix/store",
        ]
        .iter()
        .any(|p| real.starts_with(p))
    };
    // An absolute PATH may point at a private tools directory beside HOME.
    // Accept the executable there only if its canonical parent is that directory.
    let trusted_path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute() && Some(dir.as_path()) == path.parent())
        .any(|dir| dir.canonicalize().ok().as_deref() == real.parent());
    if !real.starts_with(root) && !system && !trusted_path {
        return None;
    }
    if !trusted(&real) || !trusted(path) {
        return None;
    }
    Some(Binary {
        path: path.to_owned(),
        real,
        source,
    })
}

fn versions(root: PathBuf, suffix: &str, dirs: &mut Vec<PathBuf>) {
    let Ok(items) = std::fs::read_dir(root) else {
        return;
    };
    let mut list = items
        .take(128)
        .flatten()
        .map(|item| item.path())
        .collect::<Vec<_>>();
    list.sort_by_cached_key(|path| {
        std::cmp::Reverse(
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .trim_start_matches('v')
                .split('.')
                .map(|s| s.parse::<u32>().unwrap_or_default())
                .collect::<Vec<_>>(),
        )
    });
    dirs.extend(list.into_iter().map(|path| path.join(suffix)));
}

fn roots(home: &Path, command: &str) -> Vec<PathBuf> {
    let mut dirs = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .collect::<Vec<_>>();
    dirs.extend(
        [
            ".local/bin",
            ".claude/local",
            ".opencode/bin",
            ".npm-global/bin",
            ".npm/bin",
            ".volta/bin",
            ".asdf/shims",
            ".local/share/pnpm",
            ".bun/bin",
            ".cargo/bin",
            "bin",
        ]
        .iter()
        .map(|part| home.join(part)),
    );
    for (key, suffix) in [
        ("VOLTA_HOME", "bin"),
        ("ASDF_DATA_DIR", "shims"),
        ("NVM_BIN", ""),
        ("PNPM_HOME", ""),
        ("NPM_CONFIG_PREFIX", if cfg!(windows) { "" } else { "bin" }),
        ("npm_config_prefix", if cfg!(windows) { "" } else { "bin" }),
    ] {
        if let Some(value) = std::env::var_os(key).filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(value).join(suffix));
        }
    }
    let from_env = |key: &str, relative: &str| {
        std::env::var_os(key)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(relative))
    };
    if cfg!(windows) {
        dirs.push(from_env("APPDATA", "AppData/Roaming").join("npm"));
        dirs.push(from_env("LOCALAPPDATA", "AppData/Local").join("Volta/bin"));
        for key in ["NVM_SYMLINK", "ProgramFiles", "LOCALAPPDATA"] {
            if let Some(path) = std::env::var_os(key) {
                let base = PathBuf::from(path);
                dirs.extend([
                    base.join("nodejs"),
                    base.join(format!("Programs/{command}/bin")),
                    base,
                ]);
            }
        }
        versions(from_env("NVM_HOME", "AppData/Roaming/nvm"), "", &mut dirs);
    } else {
        dirs.extend(
            [
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/snap/bin",
            ]
            .iter()
            .map(PathBuf::from),
        );
        if let Some(app) = match command {
            "cursor" => Some("Cursor"),
            "windsurf" => Some("Windsurf"),
            "codex" => Some("Codex"),
            _ => None,
        } {
            for base in [home.join("Applications"), PathBuf::from("/Applications")] {
                let app = base.join(format!("{app}.app/Contents/Resources"));
                dirs.extend([app.join("app/bin"), app]);
            }
        }
    }
    versions(
        from_env("NVM_DIR", ".nvm").join("versions/node"),
        "bin",
        &mut dirs,
    );
    versions(
        from_env("ASDF_DATA_DIR", ".asdf").join("installs/nodejs"),
        "bin",
        &mut dirs,
    );
    for root in [
        from_env("FNM_DIR", ".local/share/fnm"),
        home.join("Library/Application Support/fnm"),
        home.join(".fnm"),
        home.join("AppData/Roaming/fnm"),
    ] {
        versions(
            root.join("node-versions"),
            if cfg!(windows) {
                "installation"
            } else {
                "installation/bin"
            },
            &mut dirs,
        );
    }
    dirs
}

fn allowed(home: &Path, command: &str, path: &Path) -> bool {
    let Some(base) = path.parent() else {
        return false;
    };
    names(command)
        .iter()
        .any(|name| path.file_name() == Some(std::ffi::OsStr::new(name)))
        && roots(home, command).iter().any(|root| base == root)
}

pub fn validate_setting(id: &str, path: &str) -> Result<(), String> {
    let cmd = cli(id)?;
    if explicit(id).is_some() {
        return Err(
            "An environment override takes precedence. Change it in the daemon environment.".into(),
        );
    }
    if path.is_empty() {
        return Ok(());
    }
    let home = dirs::home_dir().ok_or("Home directory unavailable")?;
    let file = Path::new(path);
    if path.len() > 4096
        || path.chars().any(char::is_control)
        || !allowed(&home, cmd, file)
        || inspect(file, &home, "manual").is_none()
    {
        return Err(format!(
            "Choose a trusted {cmd} executable in PATH or a supported installation directory."
        ));
    }
    Ok(())
}

pub fn resolve(
    home: &Path,
    id: &str,
    config: &Value,
    refresh: bool,
) -> Result<Option<Binary>, String> {
    let command = cli(id)?;
    if let Some(file) = explicit(id) {
        return inspect(&file, home, "environment")
            .map(Some)
            .ok_or_else(|| "The environment override is unavailable or unsafe".into());
    }
    if let Some(value) = config.get(id) {
        let file = Path::new(value.as_str().ok_or("Invalid executable path")?);
        if allowed(home, command, file) {
            if let Some(bin) = inspect(file, home, "manual") {
                return Ok(Some(bin));
            }
        }
        return Err("The configured executable is unavailable or unsafe".into());
    }
    let key = format!("{}:{id}:{:?}", home.display(), std::env::var_os("PATH"));
    let cache = CACHE.get_or_init(Mutex::default);
    if !refresh {
        if let Some((at, saved)) = cache
            .lock()
            .map_err(|_| "Executable cache unavailable")?
            .get(&key)
            .cloned()
        {
            if let Some(bin) = saved {
                if at.elapsed() < Duration::from_secs(300) {
                    if let Some(checked) =
                        inspect(&bin.path, home, bin.source).filter(|fresh| fresh.real == bin.real)
                    {
                        return Ok(Some(checked));
                    }
                }
            } else if at.elapsed() < Duration::from_secs(10) {
                return Ok(None);
            }
        }
    }
    let files = names(command);
    let found = roots(home, command).into_iter().find_map(|dir| {
        files
            .iter()
            .find_map(|name| inspect(&dir.join(name), home, "auto"))
    });
    cache
        .lock()
        .map_err(|_| "Executable cache unavailable")?
        .insert(key, (Instant::now(), found.clone()));
    Ok(found)
}

pub fn search_path(bin: &Binary) -> Result<std::ffi::OsString, String> {
    let mut dirs = Vec::new();
    if let Some(parent) = bin.path.parent() {
        dirs.push(parent.to_path_buf())
    }
    if let Some(node_root) = bin.real.ancestors().find(|p| p.join("bin/node").is_file()) {
        let folder = node_root.join("bin");
        if trusted(&folder.join("node")) {
            dirs.push(folder)
        }
    }
    dirs.extend(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute()),
    );
    std::env::join_paths(dirs).map_err(|_| "Invalid executable search path".into())
}

pub fn listing() -> Result<Value, String> {
    let home = dirs::home_dir().ok_or("Home directory unavailable")?;
    let config = overrides()?;
    let rows = CLIS
        .iter()
        .map(|(id, name, _)| {
            let mut row = json!({
            "id": id, "name": name, "manual":config.get(*id), "locked":explicit(id).is_some()
            });
            match resolve(&home, id, &config, false) {
                Ok(Some(bin)) => {
                    row["path"] = json!(bin.path);
                    row["resolved"] = json!(bin.real);
                    row["source"] = json!(bin.source);
                    row["state"] = json!("detected");
                }
                Ok(None) => row["state"] = json!("missing"),
                Err(reason) => {
                    row["state"] = json!("unavailable");
                    row["reason"] = json!(reason)
                }
            }
            row
        })
        .collect::<Vec<_>>();
    Ok(json!({"agents":rows}))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn executable(home: &Path, rel: &str, mode: u32) -> PathBuf {
        let file = home.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        file
    }
    #[test]
    fn versioned_candidates_and_permissions() {
        let home = std::env::temp_dir().join(format!("mcphub-agent-paths-{}", std::process::id()));
        let older = executable(&home, ".nvm/versions/node/v9.0.0/bin/claude", 0o755);
        let newer = executable(&home, ".nvm/versions/node/v22.5.0/bin/claude", 0o755);
        let mut dirs = vec![];
        versions(home.join(".nvm/versions/node"), "bin", &mut dirs);
        assert_eq!(dirs[0], newer.parent().unwrap());
        assert_eq!(dirs[1], older.parent().unwrap());
        let link = home.join("claude");
        std::os::unix::fs::symlink(&newer, &link).unwrap();
        assert_eq!(
            inspect(&link, &home, "auto").unwrap().real,
            newer.canonicalize().unwrap()
        );
        assert!(inspect(&executable(&home, "bad", 0o644), &home, "auto").is_none());
        assert!(inspect(&executable(&home, "writable", 0o777), &home, "auto").is_none());
        assert!(inspect(Path::new("./claude"), &home, "auto").is_none());
        assert!(!allowed(
            &home,
            "claude",
            &home.join(".local/bin/not-claude")
        ));
        std::fs::remove_file(newer).unwrap();
        assert!(inspect(&link, &home, "auto").is_none());
        std::fs::remove_dir_all(home).unwrap();
    }
    #[test]
    fn rejects_unknown_clients() {
        assert!(cli("../agent").is_err());
        assert!(cli("roo").is_err());
    }
}
