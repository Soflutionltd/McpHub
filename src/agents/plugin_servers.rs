//! Serveurs MCP déclarés par les plugins : McpHub les reprend, les outils ne les reçoivent plus.
//!
//! Un plugin Claude Code peut déclarer des serveurs MCP (`.mcp.json` à sa racine, ou `mcpServers`
//! dans `.claude-plugin/plugin.json`). Livré tel quel, chaque outil qui charge le plugin branche
//! ces serveurs en direct : Claude Code, et Cursor qui importe les plugins de Claude Code.
//!
//! Avec `settings.agents.pluginServersThroughHub` (allumé tant qu'il n'est pas écrit `false`) :
//! - chaque serveur distant déclaré est ajouté à `config.json`, inactif (`"disabled": true`), sauf
//!   si un serveur du même nom ou de la même adresse y est déjà ;
//! - Claude Code reçoit une copie du plugin sans ces serveurs (`plugins/.delivered/<dossier>/`).
//!   La copie rangée reste celle de l'éditeur : la mise à jour automatique compare toujours le
//!   plugin amont à ce qui a été installé.
//!
//! La copie retire aussi ce que Claude Code ne peut pas joindre ou que le hub a déjà : un
//! serveur sans adresse (un emplacement laissé vide par l'éditeur), et un serveur que McpHub
//! connaît déjà sous le même nom ou à la même adresse, même s'il déclare sa propre connexion.
//!
//! Un serveur lancé par une commande reste dans le plugin : sa commande dépend souvent du dossier
//! du plugin (`${CLAUDE_PLUGIN_ROOT}`), que McpHub ne peut pas reprendre tel quel.

use serde_json::{json, Map, Value};
use std::path::{Component, Path, PathBuf};

use super::plugins;

/// Dossier des copies livrées, dans `plugins/`. Son nom commence par un point : `plugins::list`
/// ne le prend pas pour un plugin.
pub const DELIVERED_DIR: &str = ".delivered";
/// Change quand la façon de fabriquer la copie change : les copies sont alors refaites.
const RECIPE: &str = "2";
const ROOT_FILE: &str = ".mcp.json";
const SETTING: &str = "/settings/agents/pluginServersThroughHub";

fn manifest_path(dir: &Path) -> PathBuf {
    let cursor = dir.join(".cursor-plugin/plugin.json");
    if cursor.is_file() && dir.ends_with(plugins::CURSOR_DIR) {
        return cursor;
    }
    dir.join(".claude-plugin").join("plugin.json")
}

fn read_json(path: &Path) -> Option<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

/// Un serveur joint par une adresse écrite en clair, que le hub sait joindre avec ce qu'il
/// reprend (adresse et en-têtes). Ne sont pas repris : une adresse à compléter (`${VAR}`), une
/// commande à lancer, l'ancien transport `sse`, et un serveur qui déclare sa propre connexion
/// (`oauth`, `headersHelper`), que la reprise perdrait.
fn is_remote(entry: &Value) -> bool {
    entry.get("command").is_none()
        && entry.get("type").and_then(Value::as_str) != Some("sse")
        && entry.get("oauth").is_none()
        && entry.get("headersHelper").is_none()
        && entry.get("url").and_then(Value::as_str).is_some_and(|url| {
            (url.starts_with("https://") || url.starts_with("http://")) && !url.contains("${")
        })
}

/// Les serveurs d'un fichier de serveurs : sous `mcpServers`, ou à la racine du fichier.
fn servers_mut(file: &mut Value) -> Option<&mut Map<String, Value>> {
    if file.get("mcpServers").is_some() {
        return file.get_mut("mcpServers").and_then(Value::as_object_mut);
    }
    file.as_object_mut()
}

fn servers_of(file: &Value) -> Option<&Map<String, Value>> {
    match file.get("mcpServers") {
        Some(servers) => servers.as_object(),
        None => file.as_object(),
    }
}

/// Un chemin écrit dans le manifeste, s'il reste dans le plugin.
fn inside(written: &str) -> Option<PathBuf> {
    let path = Path::new(written);
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::Normal(name) => clean.push(name),
            _ => return None,
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

/// Les fichiers de serveurs du plugin, relatifs à `dir` : `.mcp.json`, et ceux que le manifeste
/// nomme (`"mcpServers": "./servers.json"`, ou une liste de chemins).
fn server_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = vec![PathBuf::from(ROOT_FILE)];
    match read_json(&manifest_path(dir)).map(|manifest| manifest["mcpServers"].clone()) {
        Some(Value::String(path)) => files.extend(inside(&path)),
        Some(Value::Array(paths)) => {
            files.extend(paths.iter().filter_map(Value::as_str).filter_map(inside))
        }
        _ => {}
    }
    files.dedup();
    files.retain(|file| {
        let path = dir.join(file);
        // Jamais à travers un lien : le fichier réécrit doit être celui de la copie.
        path.is_file() && !plugins::through_link(dir, file)
    });
    files
}

/// Les serveurs distants que le plugin déclare, triés par nom. Le premier fichier qui nomme un
/// serveur l'emporte.
pub fn remote_servers(dir: &Path) -> Vec<(String, Value)> {
    let mut found: Vec<(String, Value)> = Vec::new();
    let mut take = |servers: &Map<String, Value>| {
        for (name, entry) in servers {
            if is_remote(entry) && !found.iter().any(|(known, _)| known == name) {
                found.push((name.clone(), entry.clone()));
            }
        }
    };
    for file in server_files(dir) {
        if let Some(servers) = read_json(&dir.join(file)).as_ref().and_then(servers_of) {
            take(servers);
        }
    }
    if let Some(manifest) = read_json(&manifest_path(dir)) {
        if let Some(servers) = manifest["mcpServers"].as_object() {
            take(servers);
        }
    }
    let variant = dir.join(plugins::CURSOR_DIR);
    if variant.join(".cursor-plugin/plugin.json").is_file()
        && !dir.ends_with(plugins::CURSOR_DIR)
        && !variant.is_symlink()
    {
        for (name, entry) in remote_servers(&variant) {
            if !found.iter().any(|(known, _)| known == &name) {
                found.push((name, entry));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Les serveurs que le hub connaît déjà (nom, adresse), quand le réglage est allumé.
#[derive(Debug, Default, Clone)]
pub struct Hub {
    known: Vec<(String, String)>,
    relay: Option<PathBuf>,
    keep_servers: bool,
    has_switches: bool,
}

impl Hub {
    fn has(&self, name: &str, entry: &Value) -> bool {
        let address = entry.get("url").and_then(Value::as_str).unwrap_or_default();
        self.known.iter().any(|(known, url)| {
            known.eq_ignore_ascii_case(name)
                || (!address.trim().is_empty() && same_address(url, address))
        })
    }
}

/// Le réglage et les serveurs du hub. `None` quand `config.json` dit `false`, et aussi quand il
/// manque ou ne se lit pas : sans lui, les serveurs retirés des plugins ne seraient rangés nulle
/// part.
pub fn hub(config: &Path) -> Option<Hub> {
    delivery_hub(config).filter(|hub| !hub.keep_servers)
}

// Native MCP server delivery is independent from plugin activation.
pub fn delivery_hub(config: &Path) -> Option<Hub> {
    let config = read_json(config).filter(Value::is_object)?;
    let keep_servers = config.pointer(SETTING) == Some(&json!(false));
    let mut known = Vec::new();
    for key in ["servers", "mcpServers"] {
        for (name, entry) in config[key].as_object().into_iter().flatten() {
            let url = entry.get("url").and_then(Value::as_str).unwrap_or_default();
            known.push((name.clone(), url.to_string()));
        }
    }
    let relay = std::env::current_exe().ok();
    Some(Hub {
        known,
        relay,
        keep_servers,
        has_switches: config.pointer("/settings/pluginSwitches").is_some(),
    })
}

/// Un serveur sans commande ni adresse : rien que Claude Code puisse joindre.
fn is_placeholder(entry: &Value) -> bool {
    entry.get("command").is_none()
        && entry
            .get("url")
            .and_then(Value::as_str)
            .is_none_or(|url| url.trim().is_empty())
}

/// Ce que la copie livrée retire : ce que le hub reprend, ce qu'il a déjà, les emplacements vides.
fn leaves(name: &str, entry: &Value, hub: &Hub) -> bool {
    is_remote(entry)
        || is_placeholder(entry)
        || (entry.get("command").is_none() && hub.has(name, entry))
}

/// Les noms des serveurs que la copie livrée retire, triés.
fn dropped(dir: &Path, hub: &Hub) -> Vec<String> {
    if hub.keep_servers {
        return vec![];
    }
    let mut names: Vec<String> = Vec::new();
    let mut take = |servers: &Map<String, Value>| {
        for (name, entry) in servers {
            if leaves(name, entry, hub) && !names.contains(name) {
                names.push(name.clone());
            }
        }
    };
    for file in server_files(dir) {
        if let Some(servers) = read_json(&dir.join(file)).as_ref().and_then(servers_of) {
            take(servers);
        }
    }
    if let Some(manifest) = read_json(&manifest_path(dir)) {
        if let Some(servers) = manifest["mcpServers"].as_object() {
            take(servers);
        }
    }
    names.sort();
    names
}

/// Vrai quand ce plugin est livré sans une partie de ses serveurs.
pub fn takes_servers(dir: &Path, hub: Option<&Hub>) -> bool {
    hub.is_some_and(|hub| !dropped(dir, hub).is_empty())
}

pub fn relayed(dir: &Path, hub: Option<&Hub>) -> bool {
    // Keep an explicitly native legacy skill installation until a switch is configured.
    // Once configured, no MCP server preference can bypass plugin policy.
    hub.is_some_and(|h| {
        h.relay.is_some()
            && (!h.keep_servers
                || h.has_switches
                || dir.join("hooks/hooks.json").is_file()
                || dir.join("cursor/hooks/hooks.json").is_file())
    }) && super::relay::portable(dir)
}

fn relay_key(dir: &Path, hub: Option<&Hub>) -> String {
    if relayed(dir, hub) {
        format!(
            ":relay6:{}:{}:{}",
            hub.is_some_and(|h| h.keep_servers),
            plugins::fingerprint(&dir.join(plugins::CURSOR_DIR), &[]),
            hub.and_then(|h| h.relay.as_ref()).unwrap().display()
        )
    } else {
        String::new()
    }
}

/// La source du plugin dans la place de marché, relative à `plugins/`.
pub fn source_of(folder: &str, dir: &Path, hub: Option<&Hub>) -> String {
    if takes_servers(dir, hub) || relayed(dir, hub) {
        format!("./{}/{}", DELIVERED_DIR, folder)
    } else {
        format!("./{}", folder)
    }
}

/// Empreinte de ce que Claude Code reçoit : celle du plugin, et le fait qu'il soit livré sans
/// ses serveurs. Allumer ou éteindre le réglage demande donc une mise à jour à Claude Code.
pub fn delivery_fingerprint(dir: &Path, hub: Option<&Hub>) -> String {
    let content = plugins::claude_fingerprint(dir);
    match hub.map(|hub| dropped(dir, hub)) {
        Some(names) if !names.is_empty() || relayed(dir, hub) => {
            format!(
                "{}:{}{}+hub{}",
                content,
                names.join(","),
                relay_key(dir, hub),
                RECIPE
            )
        }
        _ => content,
    }
}

/// La copie livrée d'un plugin noté au manifeste avec l'empreinte `fingerprint` est-elle là ?
/// Vrai pour un plugin livré depuis son dossier d'origine.
pub fn delivery_in_place(dir: &Path, fingerprint: &str) -> bool {
    if !fingerprint.ends_with(&format!("+hub{}", RECIPE)) {
        return true;
    }
    match (dir.parent(), dir.file_name()) {
        (Some(root), Some(folder)) => {
            let Some(contents) = fingerprint.strip_suffix(&format!("+hub{RECIPE}")) else {
                return false;
            };
            delivered_root(root).join(folder).is_dir()
                && std::fs::read_to_string(stamp_path(root, &folder.to_string_lossy()))
                    .is_ok_and(|stamp| stamp == format!("{RECIPE}:{contents}"))
        }
        _ => true,
    }
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())? + "\n";
    std::fs::write(path, text).map_err(|e| format!("{}: {}", path.display(), e))
}

/// Retire d'une copie de plugin les serveurs que `leaves` désigne.
fn strip(copy: &Path, hub: &Hub) -> Result<(), String> {
    if hub.keep_servers {
        return Ok(());
    }
    for file in server_files(copy) {
        let path = copy.join(&file);
        let Some(mut content) = read_json(&path) else {
            continue;
        };
        let Some(servers) = servers_mut(&mut content) else {
            continue;
        };
        servers.retain(|name, entry| !leaves(name, entry, hub));
        // Un `.mcp.json` vide ne sert à rien ; un fichier que le manifeste nomme doit rester.
        if servers.is_empty() && file == Path::new(ROOT_FILE) {
            std::fs::remove_file(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
        } else {
            write_json(&path, &content)?;
        }
    }
    let manifest_file = manifest_path(copy);
    if let Some(mut manifest) = read_json(&manifest_file) {
        let emptied = manifest["mcpServers"].as_object_mut().map(|servers| {
            let before = servers.len();
            servers.retain(|name, entry| !leaves(name, entry, hub));
            (servers.len() != before, servers.is_empty())
        });
        if let Some((true, empty)) = emptied {
            if empty {
                if let Some(fields) = manifest.as_object_mut() {
                    fields.remove("mcpServers");
                }
            }
            write_json(&manifest_file, &manifest)?;
        }
    }
    Ok(())
}

fn delivered_root(root: &Path) -> PathBuf {
    root.join(DELIVERED_DIR)
}

fn stamp_path(root: &Path, folder: &str) -> PathBuf {
    delivered_root(root).join(format!("{}.stamp", folder))
}

/// Retire la copie livrée d'un plugin, s'il y en a une.
pub fn drop_delivered(root: &Path, folder: &str) {
    let _ = std::fs::remove_dir_all(delivered_root(root).join(folder));
    let _ = std::fs::remove_file(stamp_path(root, folder));
    // Le dossier des copies ne reste pas quand il est vide.
    let _ = std::fs::remove_dir(delivered_root(root));
}

/// Met la copie livrée du plugin `dir` dans l'état voulu : fabriquée ou refaite quand le plugin
/// a changé, retirée quand il est livré tel quel. Rend vrai quand quelque chose a été écrit.
pub fn deliver(root: &Path, dir: &Path, hub: Option<&Hub>) -> Result<bool, String> {
    let folder = dir
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let target = delivered_root(root).join(&folder);
    let stamp_file = stamp_path(root, &folder);
    let Some(hub) = hub.filter(|hub| relayed(dir, Some(hub)) || !dropped(dir, hub).is_empty())
    else {
        let existed = target.exists() || stamp_file.exists();
        drop_delivered(root, &folder);
        return Ok(existed);
    };
    let wanted = format!(
        "{}:{}:{}",
        RECIPE,
        plugins::claude_fingerprint(dir),
        dropped(dir, hub).join(",") + &relay_key(dir, Some(hub))
    );
    if target.is_dir() && std::fs::read_to_string(&stamp_file).is_ok_and(|have| have == wanted) {
        return Ok(false);
    }
    // Propre à ce processus : deux synchronisations peuvent préparer la même copie.
    let staging = delivered_root(root).join(format!("{}.new-{}", folder, std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let built = plugins::copy_dir(dir, &staging).and_then(|_| {
        let cursor = staging.join(plugins::CURSOR_DIR);
        if let Some(exe) = hub
            .relay
            .as_ref()
            .filter(|_| cursor.join(".cursor-plugin/plugin.json").is_file())
        {
            strip(&cursor, hub)?;
            super::relay::prepare(&cursor, &folder, exe)?;
        } else if cursor.is_dir() {
            std::fs::remove_dir_all(cursor).map_err(|e| e.to_string())?;
        }
        let _ = std::fs::remove_file(staging.join(plugins::SOURCE_FILE));
        strip(&staging, hub)?;
        if let Some(exe) = hub.relay.as_ref().filter(|_| super::relay::portable(dir)) {
            super::relay::prepare(&staging, &folder, exe)?;
        }
        Ok(())
    });
    if let Err(error) = built {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    let _ = std::fs::remove_file(&stamp_file);
    let _ = std::fs::remove_dir_all(&target);
    if let Err(error) = std::fs::rename(&staging, &target) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("{}: {}", target.display(), error));
    }
    std::fs::write(&stamp_file, wanted).map_err(|e| format!("{}: {}", stamp_file.display(), e))?;
    Ok(true)
}

fn same_address(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// L'entrée de `config.json` d'un serveur repris : son adresse, inactif. Les en-têtes déclarés
/// sont gardés ; sans en-tête, la connexion se fait par OAuth à la première activation.
fn hub_entry(declared: &Value) -> Value {
    let mut entry = json!({ "url": declared["url"], "disabled": true });
    match declared.get("headers").and_then(Value::as_object) {
        Some(headers) if !headers.is_empty() => entry["headers"] = json!(headers),
        _ => entry["auth"] = json!("oauth"),
    }
    entry
}

/// Écrit `config.json` par un fichier voisin renommé : jamais un fichier à moitié écrit.
fn replace_config(path: &Path, config: &Value) -> Result<(), String> {
    // Un `config.json` qui est un lien (dossier de réglages versionné) est écrit là où il est
    // vraiment : le renommage remplacerait sinon le lien par un fichier.
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path = resolved.as_path();
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())? + "\n";
    let staging = path.with_extension(format!("json.plugins-{}", std::process::id()));
    let written = std::fs::write(&staging, text)
        .and_then(|_| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&staging, path)
        })
        .map_err(|e| format!("{}: {}", path.display(), e));
    if written.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    written
}

/// Ajoute à `config.json`, inactifs, les serveurs distants du plugin `dir` qui n'y sont pas. Un
/// serveur du même nom (casse à part) ou de la même adresse n'est pas touché. Rend les noms
/// ajoutés.
pub fn adopt(config_path: &Path, dir: &Path) -> Result<Vec<String>, String> {
    let declared = remote_servers(dir);
    if declared.is_empty() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| format!("{}: {}", config_path.display(), e))?;
    let mut config: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{}: not valid JSON: {}", config_path.display(), e))?;
    // `servers` quand la config l'emploie, sinon `mcpServers` (les deux sont lus par le démon).
    let key = if config.get("servers").is_some_and(Value::is_object) {
        "servers"
    } else {
        "mcpServers"
    };
    let Some(fields) = config.as_object_mut() else {
        return Err(format!("{}: not a JSON object", config_path.display()));
    };
    let servers = fields
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("{}: \"{}\" is not an object", config_path.display(), key))?;
    let mut added = Vec::new();
    for (name, entry) in declared {
        let address = entry["url"].as_str().unwrap_or_default();
        let known = servers.iter().any(|(existing, config)| {
            existing.eq_ignore_ascii_case(&name)
                || config
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|url| same_address(url, address))
        });
        if !known {
            servers.insert(name.clone(), hub_entry(&entry));
            added.push(name);
        }
    }
    if !added.is_empty() {
        replace_config(config_path, &config)?;
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp(name: &str) -> Temp {
        let dir = std::env::temp_dir().join(format!(
            "mcphub-plugin-servers-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Temp(dir)
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Un plugin `kit` qui déclare deux serveurs distants, un local et un à compléter.
    fn kit(plugins: &Path) -> PathBuf {
        let dir = plugins.join("kit");
        write(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{"name":"kit","version":"1.0.0"}"#,
        );
        write(&dir.join("skills/a/SKILL.md"), "a");
        write(&dir.join(plugins::SOURCE_FILE), r#"{"repo":"x"}"#);
        write(&dir.join("cursor/.cursor-plugin/plugin.json"), "{}");
        write(
            &dir.join(ROOT_FILE),
            r#"{"mcpServers":{
                "tracker":{"type":"http","url":"https://mcp.example.com/mcp"},
                "notes":{"type":"http","url":"https://notes.example.com/mcp/","headers":{"X-Team":"a"}},
                "local":{"command":"node","args":["${CLAUDE_PLUGIN_ROOT}/server.js"]},
                "later":{"type":"http","url":"https://${HOST}/mcp"}
            }}"#,
        );
        dir
    }

    #[test]
    fn seuls_les_serveurs_distants_en_clair_sont_repris() {
        let root = temp("declared");
        let dir = kit(&root.0);
        let names: Vec<String> = remote_servers(&dir).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["notes", "tracker"]);

        // Forme à plat, serveurs dans le manifeste, fichier nommé par le manifeste.
        let flat = root.0.join("flat");
        write(
            &flat.join(".claude-plugin/plugin.json"),
            r#"{"name":"flat"}"#,
        );
        write(
            &flat.join(ROOT_FILE),
            r#"{"one":{"url":"https://one.example.com"}}"#,
        );
        assert_eq!(remote_servers(&flat)[0].0, "one");

        let inline = root.0.join("inline");
        write(
            &inline.join(".claude-plugin/plugin.json"),
            r#"{"name":"inline","mcpServers":{"two":{"url":"https://two.example.com"}}}"#,
        );
        assert_eq!(remote_servers(&inline)[0].0, "two");

        let named = root.0.join("named");
        write(
            &named.join(".claude-plugin/plugin.json"),
            r#"{"name":"named","mcpServers":["./conf/servers.json","../outside.json","/etc/x.json"]}"#,
        );
        write(
            &named.join("conf/servers.json"),
            r#"{"mcpServers":{"three":{"url":"https://three.example.com"}}}"#,
        );
        write(
            &root.0.join("outside.json"),
            r#"{"mcpServers":{"out":{"url":"https://out.example.com"}}}"#,
        );
        let names: Vec<String> = remote_servers(&named).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["three"], "un chemin hors du plugin n'est pas lu");

        // Ce que la reprise perdrait reste dans le plugin : l'ancien transport, une connexion
        // déclarée par le plugin.
        let own = root.0.join("own");
        write(&own.join(".claude-plugin/plugin.json"), r#"{"name":"own"}"#);
        write(
            &own.join(ROOT_FILE),
            r#"{"mcpServers":{
                "old":{"type":"sse","url":"https://old.example.com/sse"},
                "signed":{"url":"https://signed.example.com","oauth":{"clientId":"abc"}},
                "helped":{"url":"https://helped.example.com","headersHelper":"./token.sh"}
            }}"#,
        );
        assert!(remote_servers(&own).is_empty());

        // Sans serveur, ou avec un fichier illisible : rien.
        let none = root.0.join("none");
        write(
            &none.join(".claude-plugin/plugin.json"),
            r#"{"name":"none"}"#,
        );
        write(&none.join(ROOT_FILE), "{ not json");
        assert!(remote_servers(&none).is_empty());
        assert!(!takes_servers(&none, Some(&Hub::default())));
        assert!(!takes_servers(&dir, None));
        assert!(takes_servers(&dir, Some(&Hub::default())));
    }

    #[test]
    fn la_copie_retire_aussi_les_emplacements_vides_et_ce_que_le_hub_a_deja() {
        let root = temp("dropped");
        let dir = root.0.join("suite");
        write(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{"name":"suite","version":"1.0.0"}"#,
        );
        write(
            &dir.join(ROOT_FILE),
            r#"{"mcpServers":{
                "gmail":{"type":"http","url":""},
                "chat":{"type":"http","url":"https://chat.example.com/mcp","oauth":{"clientId":"x"}},
                "other":{"type":"http","url":"https://other.example.com/mcp","oauth":{"clientId":"y"}},
                "local":{"command":"node","args":["server.js"]}
            }}"#,
        );
        let config = root.0.join("config.json");
        write(
            &config,
            r#"{"servers":{"Chat":{"url":"https://elsewhere.example.com"}}}"#,
        );
        let hub = super::hub(&config).unwrap();
        // L'emplacement vide part ; « chat » aussi, le hub l'a déjà ; « other » déclare sa
        // propre connexion et le hub ne l'a pas : il reste, comme le serveur lancé par commande.
        assert_eq!(dropped(&dir, &hub), ["chat", "gmail"]);
        // Rien de cela n'est ajouté au hub.
        assert!(adopt(&config, &dir).unwrap().is_empty());
        assert!(deliver(&root.0, &dir, Some(&hub)).unwrap());
        let kept = read(&root.0.join(".delivered/suite").join(ROOT_FILE));
        let names: Vec<&String> = kept["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["local", "other"]);
        // Le hub change : l'empreinte aussi, la copie est refaite.
        let before = delivery_fingerprint(&dir, Some(&hub));
        write(&config, r#"{"servers":{}}"#);
        let empty = super::hub(&config).unwrap();
        assert_ne!(delivery_fingerprint(&dir, Some(&empty)), before);
        assert!(deliver(&root.0, &dir, Some(&empty)).unwrap());
        let kept = read(&root.0.join(".delivered/suite").join(ROOT_FILE));
        assert!(kept["mcpServers"].get("chat").is_some());
    }

    #[test]
    fn la_copie_livree_perd_ses_serveurs_distants_et_rien_d_autre() {
        let root = temp("deliver");
        let dir = kit(&root.0);
        let stored = plugins::fingerprint(&dir, &[]);
        assert_eq!(
            source_of("kit", &dir, Some(&Hub::default())),
            "./.delivered/kit"
        );
        assert_eq!(source_of("kit", &dir, None), "./kit");
        assert_ne!(
            delivery_fingerprint(&dir, Some(&Hub::default())),
            delivery_fingerprint(&dir, None)
        );
        assert_eq!(
            delivery_fingerprint(&dir, None),
            plugins::claude_fingerprint(&dir)
        );

        assert!(deliver(&root.0, &dir, Some(&Hub::default())).unwrap());
        let copy = root.0.join(DELIVERED_DIR).join("kit");
        let servers = read(&copy.join(ROOT_FILE));
        let names: Vec<&String> = servers["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(
            names,
            ["later", "local"],
            "le local et l'adresse à compléter restent"
        );
        assert_eq!(
            std::fs::read_to_string(copy.join("skills/a/SKILL.md")).unwrap(),
            "a"
        );
        assert!(copy.join(".claude-plugin/plugin.json").is_file());
        assert!(!copy.join("cursor").exists());
        assert!(!copy.join(plugins::SOURCE_FILE).exists());
        // La copie rangée n'a pas bougé, et la copie livrée n'est pas un plugin de plus.
        assert_eq!(plugins::fingerprint(&dir, &[]), stored);
        assert_eq!(plugins::list(&root.0).len(), 1);

        // Rien à refaire tant que le plugin ne change pas ; refaite quand il change.
        assert!(!deliver(&root.0, &dir, Some(&Hub::default())).unwrap());
        write(&dir.join("skills/a/SKILL.md"), "b");
        assert!(deliver(&root.0, &dir, Some(&Hub::default())).unwrap());
        assert_eq!(
            std::fs::read_to_string(copy.join("skills/a/SKILL.md")).unwrap(),
            "b"
        );
        // Une copie effacée à la main est refaite.
        std::fs::remove_dir_all(&copy).unwrap();
        assert!(deliver(&root.0, &dir, Some(&Hub::default())).unwrap());
        assert!(copy.is_dir());

        // Réglage éteint : la copie part, le dossier des copies aussi.
        assert!(deliver(&root.0, &dir, None).unwrap());
        assert!(!root.0.join(DELIVERED_DIR).exists());
        assert!(!deliver(&root.0, &dir, None).unwrap());
    }

    #[test]
    fn un_plugin_dont_tous_les_serveurs_partent_n_a_plus_de_fichier_de_serveurs() {
        let root = temp("emptied");
        let dir = root.0.join("solo");
        write(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{"name":"solo","mcpServers":{"in":{"url":"https://in.example.com"}}}"#,
        );
        write(
            &dir.join(ROOT_FILE),
            r#"{"only":{"url":"https://only.example.com"}}"#,
        );
        deliver(&root.0, &dir, Some(&Hub::default())).unwrap();
        let copy = root.0.join(DELIVERED_DIR).join("solo");
        assert!(!copy.join(ROOT_FILE).exists());
        assert_eq!(
            read(&copy.join(".claude-plugin/plugin.json")),
            json!({"name": "solo"})
        );
        assert!(remote_servers(&copy).is_empty());
    }

    #[test]
    fn les_serveurs_repris_sont_ajoutes_inactifs_sans_toucher_aux_autres() {
        let root = temp("adopt");
        let dir = kit(&root.0);
        let config = root.0.join("config.json");

        // Sans config lisible : rien n'est repris, donc rien n'est retiré des plugins.
        assert!(hub(&config).is_none());
        assert!(adopt(&config, &dir).is_err());
        write(&config, "{ not json");
        assert!(hub(&config).is_none());
        assert!(adopt(&config, &dir).is_err());

        write(
            &config,
            r#"{"servers":{
                "Tracker":{"url":"https://mine.example.com","auth":"oauth"},
                "other":{"command":"x"}
            },"settings":{"mode":"discover"}}"#,
        );
        assert!(hub(&config).is_some());
        // `tracker` existe déjà sous un autre nom de casse : pas touché. `notes` est ajouté.
        assert_eq!(adopt(&config, &dir).unwrap(), ["notes"]);
        let saved = read(&config);
        assert_eq!(
            saved["servers"]["notes"],
            json!({"url": "https://notes.example.com/mcp/", "headers": {"X-Team": "a"}, "disabled": true})
        );
        assert_eq!(
            saved["servers"]["Tracker"]["url"],
            "https://mine.example.com"
        );
        assert!(saved["servers"].get("tracker").is_none());
        assert_eq!(saved["servers"]["other"], json!({"command": "x"}));
        assert_eq!(saved["settings"], json!({"mode": "discover"}));
        // Une seconde passe n'ajoute ni n'écrit rien.
        let before = std::fs::read_to_string(&config).unwrap();
        assert!(adopt(&config, &dir).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

        // Un `config.json` qui est un lien reste un lien : c'est sa cible qui est écrite.
        #[cfg(unix)]
        {
            let real = root.0.join("real/config.json");
            write(&real, r#"{"servers":{}}"#);
            let link = root.0.join("linked.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert_eq!(adopt(&link, &dir).unwrap(), ["notes", "tracker"]);
            assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
            assert!(read(&real)["servers"].get("notes").is_some());
        }

        // Même adresse sous un autre nom : pas de doublon. Sans en-tête : OAuth.
        write(
            &config,
            r#"{"mcpServers":{"my-notes":{"url":"https://notes.example.com/mcp"}}}"#,
        );
        assert_eq!(adopt(&config, &dir).unwrap(), ["tracker"]);
        assert_eq!(
            read(&config)["mcpServers"]["tracker"],
            json!({"url": "https://mcp.example.com/mcp", "auth": "oauth", "disabled": true})
        );

        // Le réglage éteint, écrit tel quel.
        write(
            &config,
            r#"{"settings":{"agents":{"pluginServersThroughHub":false}}}"#,
        );
        assert!(hub(&config).is_none());
        write(&config, r#"{"settings":{"agents":{}}}"#);
        assert!(hub(&config).is_some());
    }
}
