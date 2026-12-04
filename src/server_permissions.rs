//! Permissions d'un serveur isolé, demandées par un agent et accordées par un humain.
//!
//! Un agent ne modifie jamais lui-même le bac à sable d'un serveur. Il demande
//! (`permission_request`) : McpHub ouvre sa fenêtre macOS de confirmation, que seul un humain
//! peut valider, puis écrit la config et relance le serveur. Retirer une permission
//! (`permission_revoke`) ne fait que restreindre : aucune confirmation. Deux sortes seulement,
//! chacune étroite :
//! - `read` : un fichier précis (jamais un dossier) ajouté à `sandbox.allowRead` ;
//! - `launch` : une application que McpHub ouvre pour le serveur (`launch.<id>`).

use serde_json::{json, Map, Value};
use std::path::Path;

pub const PERMISSION_TOOLS: &[&str] = &[
    "permissions_list",
    "permission_request",
    "permission_revoke",
];

pub fn is_permission_tool(tool: &str) -> bool {
    PERMISSION_TOOLS.contains(&tool)
}

/// Ce qui est demandé, validé avant toute fenêtre : une demande invalide n'ouvre rien.
#[derive(Debug, Clone, PartialEq)]
pub enum Grant {
    Read(String),
    Launch { id: String, entry: Value },
}

fn home() -> String {
    dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn server_arg(args: &Value) -> Result<&str, String> {
    args.get("server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "server required".to_string())
}

fn expand(path: &str, home: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => format!("{}/{}", home, rest),
        None => path.to_string(),
    }
}

/// Un fichier existant, désigné sans ambiguïté : chemin absolu ou `~/`, sans `*` ni `..`.
fn valid_read_path(path: &str, home: &str) -> Result<(), String> {
    let plain = (path.starts_with('/') || path.starts_with("~/"))
        && !path.contains('*')
        && !path.split('/').any(|part| part == "..")
        && !path.chars().any(char::is_control);
    if !plain {
        return Err(format!(
            "read: \"{}\" must be one absolute (or ~/) file path, without * or ..",
            path
        ));
    }
    if !Path::new(&expand(path, home)).is_file() {
        return Err(format!(
            "read: \"{}\" is not an existing file (folders are never opened as a whole)",
            path
        ));
    }
    Ok(())
}

/// La demande, lue et validée : `read` (un fichier) ou `launch` (une application).
pub fn parse_grant(server: &str, args: &Value) -> Result<Grant, String> {
    let home = home();
    match (args.get("read"), args.get("launch")) {
        (Some(read), None) => {
            let path = read
                .as_str()
                .ok_or_else(|| "read must be a file path".to_string())?;
            valid_read_path(path, &home)?;
            Ok(Grant::Read(path.to_string()))
        }
        (None, Some(launch)) => {
            let id = launch
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "launch.id required (e.g. \"chrome\")".to_string())?
                .to_string();
            let mut entry = launch.clone();
            if let Some(obj) = entry.as_object_mut() {
                obj.remove("id");
            }
            // Même validation que la config : une entrée refusée ici le serait au démarrage.
            crate::launcher::parse(server, Some(&json!({ id.clone(): entry.clone() })), &home)?;
            Ok(Grant::Launch { id, entry })
        }
        _ => Err("give either read (a file path) or launch ({id, app, args?, urls?})".into()),
    }
}

/// Phrase affichée dans la fenêtre de confirmation.
pub fn describe(server: &str, grant: &Grant) -> String {
    match grant {
        Grant::Read(path) => format!(
            "donne au serveur {} le droit de lire le fichier {} (lecture seule, ce fichier uniquement)",
            server, path
        ),
        Grant::Launch { id, entry } => {
            let app = entry.get("app").and_then(Value::as_str).unwrap_or("?");
            let args = entry
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            if args.is_empty() {
                format!(
                    "donne au serveur {} le droit de faire ouvrir l'application {} par McpHub (permission \"{}\")",
                    server, app, id
                )
            } else {
                format!(
                    "donne au serveur {} le droit de faire ouvrir l'application {} par McpHub, avec ces options seulement : {} (permission \"{}\")",
                    server, app, args, id
                )
            }
        }
    }
}

fn servers_key(config: &Value) -> &'static str {
    if config.get("servers").and_then(Value::as_object).is_some() {
        "servers"
    } else {
        "mcpServers"
    }
}

fn find_entry<'a>(
    config: &'a mut Value,
    name: &str,
) -> Result<(String, &'a mut Map<String, Value>), String> {
    let key = servers_key(config);
    let servers = config
        .get_mut(key)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "no servers in the McpHub config".to_string())?;
    let found = if servers.contains_key(name) {
        name.to_string()
    } else {
        servers
            .keys()
            .find(|k| k.eq_ignore_ascii_case(name))
            .cloned()
            .ok_or_else(|| format!("no server named {} (servers_list shows them)", name))?
    };
    let entry = servers
        .get_mut(&found)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("{}: invalid entry", found))?;
    Ok((found, entry))
}

/// Le réglage `sandbox` du serveur en objet modifiable. Sans réglage propre, il part du réglage
/// global (sinon le serveur perdrait ce que le global lui impose). `None` : serveur non isolé,
/// il lit déjà tout.
fn sandbox_object<'a>(
    entry: &'a mut Map<String, Value>,
    global: Option<&Value>,
) -> Option<&'a mut Map<String, Value>> {
    let current = entry.get("sandbox").cloned().or_else(|| global.cloned());
    let object = match current {
        None | Some(Value::Bool(false)) => return None,
        Some(Value::String(s)) if s == "false" || s == "off" => return None,
        Some(Value::Bool(true)) => json!({ "mode": "shield" }),
        Some(Value::String(mode)) => json!({ "mode": mode }),
        Some(Value::Object(o)) => Value::Object(o),
        Some(_) => return None,
    };
    entry.insert("sandbox".into(), object);
    entry.get_mut("sandbox").and_then(Value::as_object_mut)
}

/// Accorde la permission (appelé seulement après le clic de l'humain).
pub fn grant(config_path: &Path, server: &str, grant: &Grant) -> Result<Value, String> {
    let done = crate::config::update_raw_guarded(config_path, None, |config| {
        let global = config
            .get("settings")
            .and_then(|s| s.get("sandbox"))
            .cloned();
        let (key, entry) = find_entry(config, server)?;
        match grant {
            Grant::Read(path) => {
                let Some(sandbox) = sandbox_object(entry, global.as_ref()) else {
                    return Ok(((key, "not isolated: it can already read this file"), false));
                };
                let list = sandbox
                    .entry("allowRead")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or_else(|| "sandbox.allowRead must be a list".to_string())?;
                if list.iter().any(|v| v.as_str() == Some(path)) {
                    return Ok(((key, "already allowed"), false));
                }
                list.push(json!(path));
            }
            Grant::Launch { id, entry: launch } => {
                let map = entry
                    .entry("launch")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or_else(|| "launch must be an object".to_string())?;
                if map.get(id) == Some(launch) {
                    return Ok(((key, "already allowed"), false));
                }
                map.insert(id.clone(), launch.clone());
            }
        }
        Ok(((key, "allowed"), true))
    })?;
    let ((key, state), revision) = (done.value, done.revision);
    Ok(json!({
        "ok": true,
        "server": key,
        "state": state,
        "unchanged": state != "allowed",
        "revision": revision,
    }))
}

/// Retire une permission : `read` (le chemin) ou `launch` (l'identifiant).
pub fn revoke(config_path: &Path, args: &Value) -> Result<Value, String> {
    let server = server_arg(args)?;
    let read = args.get("read").and_then(Value::as_str);
    let launch = args.get("launch").and_then(Value::as_str);
    if read.is_some() == launch.is_some() {
        return Err("give either read (the file path) or launch (the permission id)".into());
    }
    let revision = args.get("revision").and_then(Value::as_str);
    let done = crate::config::update_raw_guarded(config_path, revision, |config| {
        let (key, entry) = find_entry(config, server)?;
        let removed = if let Some(path) = read {
            entry
                .get_mut("sandbox")
                .and_then(|s| s.get_mut("allowRead"))
                .and_then(Value::as_array_mut)
                .map(|list| {
                    let before = list.len();
                    list.retain(|v| v.as_str() != Some(path));
                    before != list.len()
                })
                .unwrap_or(false)
        } else {
            let id = launch.unwrap_or_default();
            let removed = entry
                .get_mut("launch")
                .and_then(Value::as_object_mut)
                .is_some_and(|m| m.remove(id).is_some());
            if entry
                .get("launch")
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty)
            {
                entry.remove("launch");
            }
            removed
        };
        Ok(((key, removed), removed))
    })?;
    let (key, removed) = done.value;
    Ok(json!({
        "ok": true,
        "server": key,
        "unchanged": !removed,
        "revision": done.revision,
    }))
}

/// Les permissions de chaque serveur (ou d'un seul) : fichiers lisibles, programmes permis,
/// applications que McpHub ouvre pour lui.
pub fn list(config_path: &Path, server: Option<&str>) -> Result<Value, String> {
    let (config, revision) = crate::config::read_raw_with_revision(config_path)?;
    let config = config.unwrap_or_else(|| json!({}));
    let global = config.get("settings").and_then(|s| s.get("sandbox"));
    let empty = Map::new();
    let servers = config
        .get(servers_key(&config))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut rows = Vec::new();
    for (name, entry) in servers {
        if server.is_some_and(|s| !s.eq_ignore_ascii_case(name)) || entry.get("url").is_some() {
            continue;
        }
        let sandbox = entry.get("sandbox").or(global);
        let field = |key: &str| {
            sandbox
                .and_then(|s| s.get(key))
                .cloned()
                .unwrap_or(json!([]))
        };
        let mode = match sandbox {
            None | Some(Value::Bool(false)) => Value::Null,
            Some(Value::Bool(true)) => json!("shield"),
            Some(Value::String(m)) => json!(m),
            Some(o) => o.get("mode").cloned().unwrap_or(json!("shield")),
        };
        rows.push(json!({
            "server": name,
            "sandbox": mode,
            "inherited": entry.get("sandbox").is_none() && global.is_some(),
            "allowRead": field("allowRead"),
            "allowWrite": field("allowWrite"),
            "allowExec": field("allowExec"),
            "launch": entry.get("launch").cloned().unwrap_or(json!({})),
        }));
    }
    Ok(json!({
        "servers": rows,
        "revision": revision,
        "next": "permission_request {server, read: \"~/file\"} or {server, launch: {id, app, args}}: the user approves it in a McpHub window. permission_revoke {server, read|launch} removes one.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir =
                std::env::temp_dir().join(format!("mcphub-perm-{}-{}", std::process::id(), n));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Une application que `launch` accepte sur ce système : son nom sous macOS, ailleurs le
    /// chemin absolu d'un programme (`launcher::parse`).
    fn launchable_app() -> String {
        if cfg!(target_os = "macos") {
            return "Google Chrome".to_string();
        }
        std::env::current_exe()
            .expect("programme du test")
            .to_string_lossy()
            .to_string()
    }

    fn config_file(content: Value) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new();
        let path = dir.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&content).unwrap()).unwrap();
        (dir, path)
    }

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn lecture_d_un_fichier_existant_seulement() {
        let dir = TempDir::new();
        let file = dir.path().join("Local State");
        std::fs::write(&file, "{}").unwrap();
        let file = file.to_string_lossy().to_string();
        assert_eq!(
            parse_grant("rw", &json!({"read": file})).unwrap(),
            Grant::Read(file.clone())
        );
        let folder = dir.path().to_string_lossy().to_string();
        assert!(parse_grant("rw", &json!({"read": folder}))
            .unwrap_err()
            .contains("folders"));
        assert!(parse_grant("rw", &json!({"read": format!("{}/*", folder)})).is_err());
        assert!(parse_grant("rw", &json!({"read": format!("{}/../x", folder)})).is_err());
        assert!(parse_grant("rw", &json!({"read": "relative/file"})).is_err());
        assert!(parse_grant("rw", &json!({})).is_err());
    }

    #[test]
    fn lancement_valide_comme_dans_la_config() {
        let app = launchable_app();
        let ok = parse_grant(
            "rw",
            &json!({"launch": {"id": "chrome", "app": app, "args": ["--profile-directory=*"]}}),
        )
        .unwrap();
        assert!(matches!(&ok, Grant::Launch { id, .. } if id == "chrome"));
        assert!(describe("rw", &ok).contains(&app));
        assert!(describe("rw", &ok).contains("--profile-directory=*"));
        // Une option qui commence par * laisserait passer n'importe quoi : refusée.
        assert!(parse_grant(
            "rw",
            &json!({"launch": {"id": "x", "app": app, "args": ["*"]}})
        )
        .is_err());
        assert!(parse_grant("rw", &json!({"launch": {"app": app}})).is_err());
    }

    #[test]
    fn accorde_puis_retire_une_lecture_en_gardant_le_mode() {
        let (dir, path) =
            config_file(json!({"mcpServers": {"rw": {"command": "node", "sandbox": "shield"}}}));
        let file = dir.path().join("Local State");
        std::fs::write(&file, "{}").unwrap();
        let file = file.to_string_lossy().to_string();
        let out = grant(&path, "rw", &Grant::Read(file.clone())).unwrap();
        assert_eq!(out["unchanged"], false);
        let saved = read(&path);
        assert_eq!(
            saved["mcpServers"]["rw"]["sandbox"],
            json!({"mode": "shield", "allowRead": [file]})
        );
        assert_eq!(
            grant(&path, "rw", &Grant::Read(file.clone())).unwrap()["unchanged"],
            true
        );
        let out = revoke(&path, &json!({"server": "rw", "read": file})).unwrap();
        assert_eq!(out["unchanged"], false);
        assert_eq!(
            read(&path)["mcpServers"]["rw"]["sandbox"]["allowRead"],
            json!([])
        );
    }

    #[test]
    fn part_du_reglage_global_sans_reglage_propre() {
        let (dir, path) = config_file(json!({
            "settings": {"sandbox": {"mode": "strict", "network": false}},
            "mcpServers": {"rw": {"command": "node"}}
        }));
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        let file = file.to_string_lossy().to_string();
        grant(&path, "rw", &Grant::Read(file.clone())).unwrap();
        assert_eq!(
            read(&path)["mcpServers"]["rw"]["sandbox"],
            json!({"mode": "strict", "network": false, "allowRead": [file]})
        );
    }

    #[test]
    fn serveur_non_isole_rien_a_ecrire() {
        let (dir, path) = config_file(json!({"mcpServers": {"rw": {"command": "node"}}}));
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        let out = grant(
            &path,
            "rw",
            &Grant::Read(file.to_string_lossy().to_string()),
        )
        .unwrap();
        assert_eq!(out["unchanged"], true);
        assert!(read(&path)["mcpServers"]["rw"].get("sandbox").is_none());
    }

    #[test]
    fn accorde_puis_retire_un_lancement() {
        let (_dir, path) =
            config_file(json!({"mcpServers": {"rw": {"command": "node", "sandbox": "shield"}}}));
        let app = launchable_app();
        let g = parse_grant("rw", &json!({"launch": {"id": "chrome", "app": app}})).unwrap();
        grant(&path, "rw", &g).unwrap();
        assert_eq!(
            read(&path)["mcpServers"]["rw"]["launch"],
            json!({"chrome": {"app": app}})
        );
        let listed = list(&path, Some("rw")).unwrap();
        assert_eq!(listed["servers"][0]["launch"]["chrome"]["app"], json!(app));
        assert_eq!(listed["servers"][0]["sandbox"], "shield");
        revoke(&path, &json!({"server": "rw", "launch": "chrome"})).unwrap();
        assert!(read(&path)["mcpServers"]["rw"].get("launch").is_none());
        assert!(revoke(&path, &json!({"server": "nope", "launch": "chrome"})).is_err());
    }
}
