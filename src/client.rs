//! `McpHub client` : le client Node des agents, lancé depuis un endroit fixe.
//!
//! La config d'un agent ne cite plus ni Node ni un fichier : `{"command": ".../McpHub", "args":
//! ["client"]}`. Cette commande trouve Node et lance le client installé avec le démon
//! (`~/.McpHub/client/mcphub-client.mjs`). Le chemin de Node peut changer (nvm, mise à jour), le
//! client aussi : la config de l'agent, elle, ne bouge plus.
//!
//! `McpHub client migrate` réécrit les configs qui lancent encore le client depuis un dépôt cloné
//! (`node /chemin/McpHub/client/index.js`) : un tel client change dès qu'on y change de branche.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Node 20 : la cible du client en un fichier (`--target=node20`).
const MIN_NODE_MAJOR: u32 = 20;

/// `McpHub client [path | migrate [--dry-run]]`. Sans argument : lance le client (ne rend la main
/// qu'en cas d'échec). Rien n'est écrit sur stdout hors des sous-commandes : c'est le canal MCP.
pub async fn run_cli(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None => launch().await,
        Some("path") => {
            println!("{}", crate::update::client_path().display());
            0
        }
        Some("migrate") => migrate(args.iter().skip(1).any(|a| a == "--dry-run")),
        Some(other) => {
            eprintln!(
                "Unknown subcommand: client {}\nUsage: McpHub client [path | migrate [--dry-run]]",
                other
            );
            2
        }
    }
}

// ---------------------------------------------------------------------------
// Lancement
// ---------------------------------------------------------------------------

async fn launch() -> i32 {
    // Pour développer le client : le fichier d'un dépôt cloné, choisi explicitement.
    let entry = match std::env::var_os("MCPHUB_CLIENT_ENTRY").filter(|v| !v.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => {
            let path = crate::update::client_path();
            if !path.is_file() {
                if let Err(e) = crate::update::ensure_client().await {
                    eprintln!(
                        "[McpHub] The Node client is not installed ({}) and could not be downloaded: {}",
                        path.display(),
                        e
                    );
                    return 1;
                }
            }
            path
        }
    };
    if !entry.is_file() {
        eprintln!("[McpHub] Node client not found: {}", entry.display());
        return 1;
    }
    let Some(node) = find_node() else {
        eprintln!(
            "[McpHub] Node.js {} or later was not found. Install it, or set MCPHUB_NODE to the path of the node program.",
            MIN_NODE_MAJOR
        );
        return 1;
    };
    let mut command = std::process::Command::new(&node);
    command.arg(&entry);
    run_and_replace(command, &node)
}

/// Unix : Node remplace ce processus (même PID, mêmes stdin et stdout, signaux reçus par Node).
#[cfg(unix)]
fn run_and_replace(mut command: std::process::Command, node: &Path) -> i32 {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    eprintln!("[McpHub] cannot start {}: {}", node.display(), error);
    1
}

/// Windows n'a pas d'`exec` : Node est un enfant qui hérite de stdin et stdout, et son code de
/// sortie devient celui de cette commande.
#[cfg(not(unix))]
fn run_and_replace(mut command: std::process::Command, node: &Path) -> i32 {
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("[McpHub] cannot start {}: {}", node.display(), error);
            1
        }
    }
}

fn node_name() -> &'static str {
    if cfg!(windows) {
        "node.exe"
    } else {
        "node"
    }
}

/// `v25.0.0` → (25, 0, 0), pour classer les versions installées par nvm.
fn version_of_dir(path: &Path) -> (u32, u32, u32) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut parts = name
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// Où chercher Node, par ordre de préférence : le choix explicite (`MCPHUB_NODE`), le `PATH`
/// (souvent réduit quand l'agent est une application lancée depuis le Dock), puis les endroits
/// où les gestionnaires de versions et les installateurs le posent.
fn node_candidates(
    explicit: Option<PathBuf>,
    path_env: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let node = node_name();
    let mut candidates: Vec<PathBuf> = explicit.into_iter().collect();
    if let Some(path_env) = path_env {
        candidates.extend(std::env::split_paths(path_env).map(|dir| dir.join(node)));
    }
    if let Some(home) = home {
        let mut nvm: Vec<PathBuf> = std::fs::read_dir(home.join(".nvm/versions/node"))
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        nvm.sort_by_key(|dir| std::cmp::Reverse(version_of_dir(dir)));
        candidates.extend(nvm.into_iter().map(|dir| dir.join("bin").join(node)));
        for dir in [
            ".volta/bin",
            ".local/share/fnm/aliases/default/bin",
            "Library/Application Support/fnm/aliases/default/bin",
            ".local/share/mise/shims",
            ".asdf/shims",
        ] {
            candidates.push(home.join(dir).join(node));
        }
    }
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(var) {
                candidates.push(PathBuf::from(root).join("nodejs").join(node));
            }
        }
    } else {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
            candidates.push(Path::new(dir).join(node));
        }
    }
    candidates
}

fn find_node() -> Option<PathBuf> {
    let explicit = std::env::var_os("MCPHUB_NODE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    node_candidates(
        explicit,
        std::env::var_os("PATH").as_deref(),
        dirs::home_dir().as_deref(),
    )
    .into_iter()
    .filter(|path| path.is_file())
    .find(|path| crate::codemode::node_version(path).is_some_and(|v| v.0 >= MIN_NODE_MAJOR))
}

// ---------------------------------------------------------------------------
// Configs des agents
// ---------------------------------------------------------------------------

struct AgentConfig {
    agent: &'static str,
    path: PathBuf,
}

fn agent_configs() -> Vec<AgentConfig> {
    let mut configs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        configs.push(AgentConfig {
            agent: "Claude Code",
            path: home.join(".claude.json"),
        });
        configs.push(AgentConfig {
            agent: "Cursor",
            path: home.join(".cursor").join("mcp.json"),
        });
    }
    if let Some(config_dir) = dirs::config_dir() {
        configs.push(AgentConfig {
            agent: "Claude Desktop",
            path: config_dir.join("Claude").join("claude_desktop_config.json"),
        });
    }
    configs
}

const CURSOR_PLUGIN: &str = "Cursor plugin";

/// Vrai quand le `mcp.json` d'un plugin, ou le dossier du plugin, est un lien symbolique : le
/// fichier vit alors ailleurs (souvent dans un dépôt cloné), et le réécrire modifierait ce dépôt.
fn reached_through_link(path: &Path) -> bool {
    let is_link = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
    };
    is_link(path) || path.parent().is_some_and(is_link)
}

/// Les `mcp.json` des plugins locaux de Cursor (`~/.cursor/plugins/local/<plugin>/mcp.json`) : un
/// plugin peut y lancer le client McpHub, comme une config d'agent.
fn cursor_plugin_configs(home: &Path) -> Vec<AgentConfig> {
    let Ok(plugins) = std::fs::read_dir(home.join(".cursor").join("plugins").join("local")) else {
        return Vec::new();
    };
    let mut configs: Vec<AgentConfig> = plugins
        .flatten()
        .map(|plugin| plugin.path().join("mcp.json"))
        .filter(|path| path.is_file())
        .map(|path| AgentConfig {
            agent: CURSOR_PLUGIN,
            path,
        })
        .collect();
    configs.sort_by(|a, b| a.path.cmp(&b.path));
    configs
}

/// Toutes les configs qui peuvent lancer le client : celles des agents, et les plugins locaux de
/// Cursor. `McpHub setup` n'écrit que dans celles des agents ; `client migrate` et `doctor` lisent
/// aussi les plugins, où une entrée `node <fichier>` casse de la même façon.
fn client_configs() -> Vec<AgentConfig> {
    let mut configs = agent_configs();
    if let Some(home) = dirs::home_dir() {
        configs.extend(cursor_plugin_configs(&home));
    }
    configs
}

fn file_stem_is(path: &str, expected: &str) -> bool {
    // Les deux séparateurs : une config Windows peut être lue telle quelle.
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = name.strip_suffix(".exe").unwrap_or(name);
    stem.eq_ignore_ascii_case(expected)
}

/// Un argument qui désigne le client McpHub : le fichier d'une release, ou `client/index.js` d'un
/// dépôt McpHub (reconnu à son `package.json`, sinon au nom du dossier si le dépôt a disparu).
fn names_client(arg: &str) -> bool {
    let parts: Vec<&str> = arg.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [.., file] if *file == crate::update::CLIENT_ASSET => true,
        [.., repo, "client", "index.js"] => {
            let package = Path::new(arg).with_file_name("package.json");
            match std::fs::read_to_string(package) {
                Ok(text) => serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("name").and_then(Value::as_str).map(String::from))
                    .is_some_and(|name| name == "mcphub-client"),
                Err(_) => repo.to_lowercase().contains("mcphub"),
            }
        }
        _ => false,
    }
}

#[derive(Debug, PartialEq)]
enum EntryKind {
    /// `node <client>` : à réécrire.
    Legacy,
    /// Déjà `McpHub client`.
    Current,
    Other,
}

fn entry_kind(entry: &Value) -> EntryKind {
    let Some(command) = entry.get("command").and_then(Value::as_str) else {
        return EntryKind::Other;
    };
    let args: Vec<&str> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if file_stem_is(command, "mcphub") && args == ["client"] {
        EntryKind::Current
    // Le client seul : une entrée qui passe d'autres arguments à Node n'est pas réécrite, ils
    // seraient perdus.
    } else if file_stem_is(command, "node") && args.len() == 1 && names_client(args[0]) {
        EntryKind::Legacy
    } else {
        EntryKind::Other
    }
}

/// Chemins (suite de clés) des entrées de serveurs MCP d'une config d'agent : `mcpServers` à la
/// racine, et celui de chaque projet (`projects.<dossier>.mcpServers`, Claude Code).
fn server_entries(config: &Value) -> Vec<(Vec<String>, &Value)> {
    fn collect<'a>(
        prefix: &[String],
        holder: &'a Value,
        entries: &mut Vec<(Vec<String>, &'a Value)>,
    ) {
        if let Some(servers) = holder.get("mcpServers").and_then(Value::as_object) {
            for (name, entry) in servers {
                let mut path = prefix.to_vec();
                path.push("mcpServers".into());
                path.push(name.clone());
                entries.push((path, entry));
            }
        }
    }
    let mut entries = Vec::new();
    collect(&[], config, &mut entries);
    if let Some(projects) = config.get("projects").and_then(Value::as_object) {
        for (project, holder) in projects {
            collect(&["projects".into(), project.clone()], holder, &mut entries);
        }
    }
    entries
}

fn skip_whitespace(bytes: &[u8], mut at: usize) -> usize {
    while bytes.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
        at += 1;
    }
    at
}

/// Fin (exclue) de la chaîne JSON qui commence à `at`.
fn skip_string(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'"') {
        return None;
    }
    let mut i = at + 1;
    loop {
        match bytes.get(i)? {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// Fin (exclue) de la valeur JSON qui commence à `at`.
fn skip_value(bytes: &[u8], at: usize) -> Option<usize> {
    match bytes.get(at)? {
        b'"' => skip_string(bytes, at),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut i = at;
            loop {
                match bytes.get(i)? {
                    b'"' => {
                        i = skip_string(bytes, i)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            let mut i = at;
            while bytes
                .get(i)
                .is_some_and(|b| !b.is_ascii_whitespace() && !b",}]".contains(b))
            {
                i += 1;
            }
            (i > at).then_some(i)
        }
    }
}

/// Position, dans le texte d'un document JSON, de la valeur au bout de `path` (une suite de clés
/// d'objets). Sert à ne réécrire qu'une entrée : l'ordre des clés, l'indentation et tout le reste
/// du fichier de l'agent restent tels que leur propriétaire les a écrits.
fn value_span(text: &str, path: &[String]) -> Option<std::ops::Range<usize>> {
    let bytes = text.as_bytes();
    let mut at = skip_whitespace(bytes, 0);
    for key in path {
        if bytes.get(at) != Some(&b'{') {
            return None;
        }
        at = skip_whitespace(bytes, at + 1);
        loop {
            let key_end = skip_string(bytes, at)?;
            let found: String = serde_json::from_str(&text[at..key_end]).ok()?;
            at = skip_whitespace(bytes, key_end);
            if bytes.get(at) != Some(&b':') {
                return None;
            }
            at = skip_whitespace(bytes, at + 1);
            if &found == key {
                break;
            }
            at = skip_whitespace(bytes, skip_value(bytes, at)?);
            if bytes.get(at) != Some(&b',') {
                return None;
            }
            at = skip_whitespace(bytes, at + 1);
        }
    }
    Some(at..skip_value(bytes, at)?)
}

fn set_at(config: &mut Value, path: &[String], value: Value) -> Option<()> {
    let (last, parents) = path.split_last()?;
    let mut holder = config;
    for key in parents {
        holder = holder.get_mut(key)?;
    }
    holder.as_object_mut()?.insert(last.clone(), value);
    Some(())
}

#[derive(Debug, Default, PartialEq)]
struct Rewrite {
    /// Nouveau texte de la config, si une entrée a été réécrite.
    text: Option<String>,
    /// Entrées réécrites, sous la forme `mcpServers.McpHub`.
    migrated: Vec<String>,
    /// Entrées déjà à jour.
    current: Vec<String>,
}

/// Réécrit en `McpHub client` chaque entrée d'une config d'agent qui lance le client par
/// `node <fichier>`. Les autres clés de l'entrée (`env`…) sont gardées.
fn rewrite_config(text: &str, hub_binary: &str) -> Result<Rewrite, String> {
    let config: Value = serde_json::from_str(text).map_err(|e| format!("not valid JSON: {}", e))?;
    let mut rewrite = Rewrite::default();
    let mut expected = config.clone();
    let mut replacements: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for (path, entry) in server_entries(&config) {
        let label = path.join(".");
        match entry_kind(entry) {
            EntryKind::Other => continue,
            EntryKind::Current => {
                rewrite.current.push(label);
                continue;
            }
            EntryKind::Legacy => {}
        }
        let mut updated = entry.clone();
        let fields = updated
            .as_object_mut()
            .ok_or_else(|| format!("{} is not an object", label))?;
        fields.insert("command".into(), Value::String(hub_binary.to_string()));
        fields.insert("args".into(), serde_json::json!(["client"]));
        let span = value_span(text, &path).ok_or_else(|| format!("{} not located", label))?;
        let line_start = text[..span.start].rfind('\n').map_or(0, |i| i + 1);
        let indent: String = text[line_start..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let pretty = serde_json::to_string_pretty(&updated).map_err(|e| e.to_string())?;
        replacements.push((span, pretty.replace('\n', &format!("\n{}", indent))));
        set_at(&mut expected, &path, updated).ok_or_else(|| format!("{} not located", label))?;
        rewrite.migrated.push(label);
    }
    if replacements.is_empty() {
        return Ok(rewrite);
    }
    // De la fin vers le début : chaque remplacement laisse intactes les positions qui le précèdent.
    replacements.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    let mut new_text = text.to_string();
    for (span, replacement) in replacements {
        new_text.replace_range(span, &replacement);
    }
    // Garde-fou : le fichier produit dit exactement ce qui était voulu, rien d'autre n'a bougé.
    let reread: Value = serde_json::from_str(&new_text)
        .map_err(|e| format!("the rewritten config is not valid JSON: {}", e))?;
    if reread != expected {
        return Err("the rewritten config differs from the intended one".into());
    }
    rewrite.text = Some(new_text);
    Ok(rewrite)
}

/// Remplace le fichier d'un agent : copie de sauvegarde à côté, écriture dans un fichier voisin
/// puis renommage. Refusé si l'agent a modifié son fichier entre la lecture et l'écriture.
fn replace_file(path: &Path, original: &str, new_text: &str) -> Result<PathBuf, String> {
    // Un fichier de config tenu par un lien symbolique (dotfiles) : c'est la cible qui est
    // réécrite, le lien reste un lien.
    let path = &std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or("config path without a file name")?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = path.with_file_name(format!("{}.mcphub-backup-{}", name, stamp));
    let tmp = path.with_file_name(format!("{}.mcphub-tmp-{}", name, std::process::id()));
    let unchanged = || -> Result<(), String> {
        if std::fs::read_to_string(path).map_err(|e| e.to_string())? != original {
            return Err("the agent changed its config meanwhile: run the command again".into());
        }
        Ok(())
    };
    unchanged()?;
    std::fs::copy(path, &backup).map_err(|e| format!("backup failed: {}", e))?;
    let write = || -> Result<(), String> {
        std::fs::write(&tmp, new_text).map_err(|e| e.to_string())?;
        let permissions = std::fs::metadata(path)
            .map_err(|e| e.to_string())?
            .permissions();
        std::fs::set_permissions(&tmp, permissions).map_err(|e| e.to_string())?;
        // Au plus près du renommage : la fenêtre où une écriture de l'agent serait perdue est infime.
        unchanged()?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&backup);
    })?;
    Ok(backup)
}

fn migrate(dry_run: bool) -> i32 {
    let hub_binary = match std::env::current_exe() {
        Ok(path) => path.to_string_lossy().to_string(),
        Err(e) => {
            eprintln!("✗ current executable: {}", e);
            return 1;
        }
    };
    let mut failed = false;
    let mut migrated = 0;
    for config in client_configs() {
        let text = match std::fs::read_to_string(&config.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                eprintln!("✗ {} ({}): {}", config.agent, config.path.display(), e);
                failed = true;
                continue;
            }
        };
        let rewrite = match rewrite_config(&text, &hub_binary) {
            Ok(rewrite) => rewrite,
            Err(e) => {
                eprintln!("✗ {} ({}): {}", config.agent, config.path.display(), e);
                failed = true;
                continue;
            }
        };
        for entry in &rewrite.current {
            println!("✓ {}: {} already runs `McpHub client`", config.agent, entry);
        }
        let Some(new_text) = &rewrite.text else {
            if rewrite.current.is_empty() {
                println!(
                    "- {}: no McpHub client entry in {}",
                    config.agent,
                    config.path.display()
                );
            }
            continue;
        };
        if config.agent == CURSOR_PLUGIN && reached_through_link(&config.path) {
            eprintln!(
                "✗ {} ({}): {} still runs `node <file>`, but this plugin is a symbolic link and McpHub does not rewrite a file that lives in another folder. Change it there to run `{} client`.",
                config.agent,
                config.path.display(),
                rewrite.migrated.join(", "),
                hub_binary
            );
            failed = true;
            continue;
        }
        if dry_run {
            for entry in &rewrite.migrated {
                println!(
                    "→ {}: {} would run `{} client` ({})",
                    config.agent,
                    entry,
                    hub_binary,
                    config.path.display()
                );
            }
            migrated += rewrite.migrated.len();
            continue;
        }
        match replace_file(&config.path, &text, new_text) {
            Ok(backup) => {
                for entry in &rewrite.migrated {
                    println!(
                        "✓ {}: {} now runs `{} client` (backup: {})",
                        config.agent,
                        entry,
                        hub_binary,
                        backup.display()
                    );
                }
                migrated += rewrite.migrated.len();
            }
            Err(e) => {
                eprintln!("✗ {} ({}): {}", config.agent, config.path.display(), e);
                failed = true;
            }
        }
    }
    if migrated > 0 && !dry_run {
        println!("Restart the agents (or their McpHub server) to use the installed client.");
    }
    if failed {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// `McpHub setup` : le démon au démarrage de la session, et McpHub branché dans chaque agent installé
// ---------------------------------------------------------------------------

const HUB_ENTRY: &str = "McpHub";

/// Une entrée de serveur MCP qui mène déjà à McpHub : le binaire (quel que soit son mode), le
/// client lancé par Node, l'adresse du démon, ou une entrée active qui porte son nom.
fn reaches_hub(name: &str, entry: &Value, port: u16) -> bool {
    // Une entrée que l'agent ne lance pas ne branche rien.
    if entry.get("disabled").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if name.eq_ignore_ascii_case(HUB_ENTRY) || entry_kind(entry) != EntryKind::Other {
        return true;
    }
    if entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| file_stem_is(c, "mcphub"))
    {
        return true;
    }
    let local = [
        format!("://127.0.0.1:{}/", port),
        format!("://localhost:{}/", port),
    ];
    let points_here = |text: &str| local.iter().any(|l| format!("{}/", text).contains(l));
    entry
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(points_here)
        || entry
            .get("args")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().filter_map(Value::as_str).any(points_here))
}

#[derive(Debug, PartialEq)]
enum Connect {
    /// Une entrée mène déjà à McpHub (son chemin, `mcpServers.McpHub`).
    Already(String),
    /// Le nouveau texte de la config, avec l'entrée ajoutée.
    Add(String),
}

/// Ajoute `mcpServers.McpHub` à la config d'un agent, sans toucher au reste du fichier (ni son
/// ordre, ni sa mise en page). Rien n'est ajouté quand une entrée mène déjà à McpHub.
fn connect_config(text: &str, entry: &Value, port: u16) -> Result<Connect, String> {
    // Une marque d'ordre d'octets en tête (éditeurs Windows) est gardée telle quelle.
    if let Some(body) = text.strip_prefix('\u{feff}') {
        return Ok(match connect_config(body, entry, port)? {
            Connect::Add(new_text) => Connect::Add(format!("\u{feff}{}", new_text)),
            already => already,
        });
    }
    if text.trim().is_empty() {
        let fresh = serde_json::json!({ "mcpServers": { HUB_ENTRY: entry } });
        let pretty = serde_json::to_string_pretty(&fresh).map_err(|e| e.to_string())?;
        return Ok(Connect::Add(pretty + "\n"));
    }
    let config: Value = serde_json::from_str(text).map_err(|e| format!("not valid JSON: {}", e))?;
    let root = config
        .as_object()
        .ok_or("the config is not a JSON object")?;
    // Les serveurs de l'utilisateur seulement : une entrée propre à un projet de Claude Code
    // (`projects.<dossier>.mcpServers`) ne branche McpHub que dans ce dossier.
    if let Some((path, _)) = server_entries(&config)
        .into_iter()
        .find(|(path, entry)| path.len() == 2 && reaches_hub(&path[1], entry, port))
    {
        return Ok(Connect::Already(path.join(".")));
    }
    // Où insérer : en tête de `mcpServers` s'il existe, sinon en tête du fichier.
    let servers = root.get("mcpServers");
    if servers.is_some_and(|s| !s.is_object()) {
        return Err("mcpServers is not a JSON object".into());
    }
    let (holder_path, key, value, holder_is_empty) = match servers.and_then(Value::as_object) {
        Some(existing) => (
            vec!["mcpServers".to_string()],
            HUB_ENTRY,
            entry.clone(),
            existing.is_empty(),
        ),
        None => (
            Vec::new(),
            "mcpServers",
            serde_json::json!({ HUB_ENTRY: entry }),
            root.is_empty(),
        ),
    };
    let span = value_span(text, &holder_path).ok_or("mcpServers not located")?;
    // Le retrait des clés de cet objet : celui de sa première clé, sinon deux espaces de plus que
    // la ligne où il s'ouvre.
    let line_start = text[..span.start].rfind('\n').map_or(0, |i| i + 1);
    let holder_indent: String = text[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let after_brace = &text[span.start + 1..span.end];
    let first_key_indent = after_brace
        .strip_prefix('\n')
        .or_else(|| after_brace.strip_prefix("\r\n"))
        .filter(|_| !holder_is_empty)
        .map(|rest| {
            rest.chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .collect::<String>()
        });
    let indent = first_key_indent.unwrap_or_else(|| format!("{}  ", holder_indent));
    let pretty = serde_json::to_string_pretty(&value)
        .map_err(|e| e.to_string())?
        .replace('\n', &format!("\n{}", indent));
    let key_text = serde_json::to_string(key).map_err(|e| e.to_string())?;
    // Les fins de ligne du fichier (CRLF sous Windows) valent aussi pour ce qui est ajouté.
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let lines = |block: String| block.replace('\n', newline);
    let mut new_text = text.to_string();
    if holder_is_empty {
        // `{}` ou `{ }` : l'objet entier est réécrit.
        new_text.replace_range(
            span,
            &lines(format!(
                "{{\n{}{}: {}\n{}}}",
                indent, key_text, pretty, holder_indent
            )),
        );
    } else {
        new_text.insert_str(
            span.start + 1,
            &lines(format!("\n{}{}: {},", indent, key_text, pretty)),
        );
    }
    // Garde-fou : le fichier produit dit exactement ce qui était voulu, rien d'autre n'a bougé.
    let mut expected = config.clone();
    let holder = holder_path
        .iter()
        .try_fold(&mut expected, |v, k| v.get_mut(k))
        .and_then(Value::as_object_mut)
        .ok_or("mcpServers not located")?;
    holder.insert(key.to_string(), value);
    let reread: Value = serde_json::from_str(&new_text)
        .map_err(|e| format!("the rewritten config is not valid JSON: {}", e))?;
    if reread != expected {
        return Err("the rewritten config differs from the intended one".into());
    }
    Ok(Connect::Add(new_text))
}

/// L'extension McpHub de Claude Desktop (`mcphub.mcpb`) est installée : Claude Desktop est déjà
/// branché, une entrée de plus dans sa config ferait deux McpHub.
fn desktop_extension_installed(config_path: &Path) -> bool {
    let Some(dir) = config_path.parent() else {
        return false;
    };
    std::fs::read_dir(dir.join("Claude Extensions"))
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .contains("mcphub")
            })
        })
        .unwrap_or(false)
}

/// Un agent est installé sur cette machine : son fichier de config existe, ou le dossier qui le
/// contient (Claude Code : `~/.claude`).
fn agent_present(config: &AgentConfig) -> bool {
    if config.path.exists() {
        return true;
    }
    match config.agent {
        "Claude Code" => dirs::home_dir().is_some_and(|h| h.join(".claude").is_dir()),
        _ => config.path.parent().is_some_and(Path::is_dir),
    }
}

/// Le démon écoute sur son port : essayé une fois par seconde, `seconds` fois au plus.
fn daemon_answers(port: u16, seconds: u64) -> bool {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    for attempt in 0..seconds.max(1) {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        if std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500))
            .is_ok()
        {
            return true;
        }
    }
    false
}

/// `McpHub setup [--dry-run] [--no-daemon]` : tout ce qu'il reste à faire après avoir posé le
/// binaire. Démarre le démon à l'ouverture de session, puis ajoute McpHub à chaque agent installé
/// (Claude Code, Cursor, Claude Desktop) qui ne l'a pas encore, avec une sauvegarde du fichier.
pub fn setup(args: &[String]) -> i32 {
    if let Some(unknown) = args
        .iter()
        .find(|a| !["--dry-run", "--no-daemon"].contains(&a.as_str()))
    {
        eprintln!(
            "Unknown option: setup {}\nUsage: McpHub setup [--dry-run] [--no-daemon]",
            unknown
        );
        return 2;
    }
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let hub_binary = match std::env::current_exe() {
        Ok(path) => path.to_string_lossy().to_string(),
        Err(e) => {
            eprintln!("✗ current executable: {}", e);
            return 1;
        }
    };
    let port = crate::instance::current().port;
    let mut failed = false;
    if !args.iter().any(|a| a == "--no-daemon") {
        // Un démon installé et qui répond est laissé tel quel : le réinstaller le relancerait et
        // couperait les agents en cours.
        if crate::install::is_installed() && daemon_answers(port, 1) {
            println!("✓ The McpHub daemon is running and starts at login");
        } else if dry_run {
            println!("→ the McpHub daemon would be set to start at login (McpHub install)");
        } else {
            crate::install::install();
            println!();
            if !daemon_answers(port, 30) {
                eprintln!(
                    "✗ The McpHub daemon does not answer on 127.0.0.1:{} yet: `McpHub doctor` says why",
                    port
                );
                failed = true;
            }
        }
    }
    // Avec Node, le client partage le démon entre tous les agents ; sans Node, chaque agent lance
    // McpHub lui-même (mêmes serveurs, mêmes protections, un processus par agent).
    let mode = if find_node().is_some() {
        "client"
    } else {
        "stdio"
    };
    let entry = serde_json::json!({ "command": hub_binary, "args": [mode] });
    let mut connected: Vec<&str> = Vec::new();
    let mut found = false;
    for config in agent_configs() {
        if !agent_present(&config) {
            continue;
        }
        found = true;
        let shown = config.path.display();
        if config.agent == "Claude Desktop" && desktop_extension_installed(&config.path) {
            println!("✓ {}: the McpHub extension is installed", config.agent);
            continue;
        }
        let text = match std::fs::read_to_string(&config.path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                eprintln!("✗ {} ({}): {}", config.agent, shown, e);
                failed = true;
                continue;
            }
        };
        let new_text = match connect_config(text.as_deref().unwrap_or(""), &entry, port) {
            Ok(Connect::Already(path)) => {
                println!(
                    "✓ {}: already connected ({} in {})",
                    config.agent, path, shown
                );
                continue;
            }
            Ok(Connect::Add(new_text)) => new_text,
            Err(e) => {
                eprintln!("✗ {} ({}): {}", config.agent, shown, e);
                failed = true;
                continue;
            }
        };
        if dry_run {
            println!(
                "→ {}: McpHub would be added to {} (`{} {}`)",
                config.agent, shown, hub_binary, mode
            );
            continue;
        }
        let written = match &text {
            Some(original) => replace_file(&config.path, original, &new_text)
                .map(|backup| format!(" (backup: {})", backup.display())),
            // Pas encore de fichier : créé, jamais par-dessus un fichier apparu entre-temps.
            None => std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&config.path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, new_text.as_bytes()))
                .map(|_| String::new())
                .map_err(|e| e.to_string()),
        };
        match written {
            Ok(backup) => {
                println!("✓ {}: McpHub added to {}{}", config.agent, shown, backup);
                connected.push(config.agent);
            }
            Err(e) => {
                eprintln!("✗ {} ({}): {}", config.agent, shown, e);
                failed = true;
            }
        }
    }
    if !found {
        println!(
            "- No agent found (Claude Code, Cursor, Claude Desktop). Connect yours by hand: {}",
            entry
        );
    }
    if !connected.is_empty() {
        println!(
            "Restart {} to load McpHub. Then add servers: McpHub dashboard (Library tab), or ask your agent.",
            connected.join(", ")
        );
    }
    if mode == "stdio" && (dry_run || !connected.is_empty()) {
        println!("Node {} or later was not found: each agent runs its own McpHub. Install Node and run `McpHub setup` again to share one.", MIN_NODE_MAJOR);
    }
    i32::from(failed)
}

/// Pour `McpHub doctor` : les configs d'agents qui lancent encore le client par `node <fichier>`.
pub fn legacy_configs() -> Vec<String> {
    legacy_among(client_configs())
}

fn legacy_among(configs: Vec<AgentConfig>) -> Vec<String> {
    configs
        .into_iter()
        .filter_map(|config| {
            let text = std::fs::read_to_string(&config.path).ok()?;
            let value: Value = serde_json::from_str(&text).ok()?;
            server_entries(&value)
                .iter()
                .any(|(_, entry)| entry_kind(entry) == EntryKind::Legacy)
                .then(|| format!("{} ({})", config.agent, config.path.display()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HUB: &str = "/Users/me/.local/bin/McpHub";

    #[test]
    fn reconnait_les_entrees_du_client() {
        let legacy = json!({"command": "/usr/local/bin/node", "args": ["/Users/me/.McpHub/client/mcphub-client.mjs"]});
        assert_eq!(entry_kind(&legacy), EntryKind::Legacy);
        // Dépôt cloné disparu : reconnu au nom du dossier.
        let clone = json!({"command": "node", "args": ["/nulle/part/McpHub/client/index.js"]});
        assert_eq!(entry_kind(&clone), EntryKind::Legacy);
        let windows = json!({"command": "C:\\Program Files\\nodejs\\node.exe", "args": ["C:\\Users\\me\\.McpHub\\client\\mcphub-client.mjs"]});
        assert_eq!(entry_kind(&windows), EntryKind::Legacy);
        let current = json!({"command": HUB, "args": ["client"]});
        assert_eq!(entry_kind(&current), EntryKind::Current);
        // Un autre serveur Node, un `client/index.js` qui n'est pas McpHub, une entrée par URL.
        for other in [
            json!({"command": "node", "args": ["/nulle/part/autre/client/index.js"]}),
            json!({"command": "node", "args": ["/nulle/part/McpHub/server.js"]}),
            json!({"command": "npx", "args": ["-y", "mcphub-client.mjs"]}),
            json!({"url": "http://127.0.0.1:24680/mcp"}),
            json!({"command": HUB, "args": ["stdio"]}),
            json!({"command": "node", "args": ["--inspect", "/nulle/part/McpHub/client/index.js"]}),
        ] {
            assert_eq!(entry_kind(&other), EntryKind::Other, "{}", other);
        }
    }

    #[test]
    fn un_client_index_js_est_reconnu_a_son_package_json() {
        let dir = std::env::temp_dir().join(format!("mcphub-client-pkg-{}", std::process::id()));
        let client = dir.join("depot").join("client");
        std::fs::create_dir_all(&client).expect("dossier");
        let arg = client.join("index.js").to_string_lossy().to_string();
        std::fs::write(client.join("package.json"), r#"{"name": "mcphub-client"}"#)
            .expect("package");
        assert!(names_client(&arg));
        std::fs::write(client.join("package.json"), r#"{"name": "autre"}"#).expect("package");
        assert!(!names_client(&arg));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_reecriture_ne_touche_que_l_entree_du_client() {
        let text = r#"{
  "zeta": "garde sa place avant alpha",
  "mcpServers": {
    "autre": { "command": "npx", "args": ["-y", "x"] },
    "McpHub": {
      "command": "/Users/me/.nvm/versions/node/v25.0.0/bin/node",
      "args": ["/nulle/part/McpHub/client/index.js"],
      "env": { "MCPHUB_PROJECTS": "/tmp/p \"x\" {}.json" }
    }
  },
  "alpha": [1, 2, {"mcpServers": "piège"}]
}
"#;
        let rewrite = rewrite_config(text, HUB).expect("réécriture");
        assert_eq!(rewrite.migrated, vec!["mcpServers.McpHub"]);
        let new_text = rewrite.text.expect("texte");
        let before = text.find("\"McpHub\": ").expect("avant") + "\"McpHub\": ".len();
        assert_eq!(new_text[..before], text[..before], "le début est intact");
        let tail = "\n  },\n  \"alpha\": [1, 2, {\"mcpServers\": \"piège\"}]\n}\n";
        assert!(
            new_text.ends_with(tail),
            "la fin est intacte : {}",
            new_text
        );
        let value: Value = serde_json::from_str(&new_text).expect("JSON");
        assert_eq!(
            value["mcpServers"]["McpHub"],
            json!({
                "command": HUB,
                "args": ["client"],
                "env": { "MCPHUB_PROJECTS": "/tmp/p \"x\" {}.json" }
            })
        );
        // Indentation de l'entrée reprise, et rien à refaire au deuxième passage.
        assert!(new_text.contains("\n      \"command\": \"/Users/me/.local/bin/McpHub\""));
        let again = rewrite_config(&new_text, HUB).expect("deuxième passage");
        assert_eq!(again.text, None);
        assert_eq!(again.current, vec!["mcpServers.McpHub"]);
    }

    #[test]
    fn les_entrees_par_projet_sont_reecrites_aussi() {
        let text = r#"{"projects":{"/Users/me/a.b":{"mcpServers":{"hub":{"command":"node","args":["/x/McpHub/client/index.js"]}}}},"mcpServers":{"McpHub":{"command":"node","args":["/x/.McpHub/client/mcphub-client.mjs"]}}}"#;
        let rewrite = rewrite_config(text, HUB).expect("réécriture");
        assert_eq!(rewrite.migrated.len(), 2);
        let value: Value = serde_json::from_str(&rewrite.text.expect("texte")).expect("JSON");
        assert_eq!(
            value["projects"]["/Users/me/a.b"]["mcpServers"]["hub"],
            json!({"command": HUB, "args": ["client"]})
        );
        assert_eq!(
            value["mcpServers"]["McpHub"],
            json!({"command": HUB, "args": ["client"]})
        );
    }

    #[test]
    fn config_sans_client_ou_illisible() {
        let none =
            rewrite_config(r#"{"mcpServers": {"a": {"url": "https://x"}}}"#, HUB).expect("ok");
        assert_eq!(none, Rewrite::default());
        assert!(rewrite_config("{ pas du json", HUB).is_err());
    }

    #[test]
    fn remplacement_du_fichier_avec_sauvegarde() {
        let dir = std::env::temp_dir().join(format!("mcphub-client-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dossier");
        let path = dir.join("mcp.json");
        std::fs::write(&path, "ancien").expect("fichier");
        let backup = replace_file(&path, "ancien", "nouveau").expect("remplacement");
        assert_eq!(std::fs::read_to_string(&path).expect("lu"), "nouveau");
        assert_eq!(
            std::fs::read_to_string(&backup).expect("sauvegarde"),
            "ancien"
        );
        // L'agent a réécrit son fichier entre-temps : rien n'est écrasé, aucun fichier ne traîne.
        let error = replace_file(&path, "ancien", "encore").expect_err("refus");
        assert!(error.contains("meanwhile"), "{}", error);
        assert_eq!(std::fs::read_to_string(&path).expect("lu"), "nouveau");
        assert_eq!(std::fs::read_dir(&dir).expect("dossier").count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ordre_de_recherche_de_node() {
        let home = std::env::temp_dir().join(format!("mcphub-client-node-{}", std::process::id()));
        for version in ["v20.11.0", "v25.0.0", "v22.3.1"] {
            std::fs::create_dir_all(home.join(".nvm/versions/node").join(version)).expect("nvm");
        }
        let path_env = std::env::join_paths(["/premier", "/second"]).expect("PATH");
        let candidates = node_candidates(
            Some(PathBuf::from("/choisi/node")),
            Some(path_env.as_os_str()),
            Some(&home),
        );
        let node = node_name();
        assert_eq!(candidates[0], PathBuf::from("/choisi/node"));
        assert_eq!(candidates[1], Path::new("/premier").join(node));
        assert_eq!(candidates[2], Path::new("/second").join(node));
        let nvm: Vec<_> = candidates[3..6]
            .iter()
            .map(|p| version_of_dir(p.parent().and_then(Path::parent).expect("version")))
            .collect();
        assert_eq!(nvm, vec![(25, 0, 0), (22, 3, 1), (20, 11, 0)]);
        let _ = std::fs::remove_dir_all(&home);
    }

    fn hub_entry() -> Value {
        serde_json::json!({ "command": "/Users/me/.local/bin/McpHub", "args": ["client"] })
    }

    fn added(text: &str) -> String {
        match connect_config(text, &hub_entry(), 24680).unwrap() {
            Connect::Add(new_text) => new_text,
            Connect::Already(path) => panic!("already connected by {}", path),
        }
    }

    #[test]
    fn setup_ajoute_mcphub_sans_toucher_au_reste() {
        // Un `mcpServers` déjà rempli : McpHub en tête, le reste au caractère près.
        let text = "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"other\": { \"command\": \"npx\", \"args\": [\"-y\", \"x\"] }\n  },\n  \"last\": [1,   2]\n}\n";
        let new_text = added(text);
        assert_eq!(
            new_text,
            "{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"McpHub\": {\n      \"args\": [\n        \"client\"\n      ],\n      \"command\": \"/Users/me/.local/bin/McpHub\"\n    },\n    \"other\": { \"command\": \"npx\", \"args\": [\"-y\", \"x\"] }\n  },\n  \"last\": [1,   2]\n}\n"
        );
        // Un fichier à tabulations : la clé est au retrait de ses voisines.
        let tabs = added("{\n\t\"mcpServers\": {\n\t\t\"other\": {}\n\t}\n}");
        assert!(
            tabs.contains("{\n\t\t\"McpHub\": {\n\t\t  \"args\""),
            "{}",
            tabs
        );
        assert!(tabs.ends_with("},\n\t\t\"other\": {}\n\t}\n}"), "{}", tabs);
    }

    #[test]
    fn setup_cree_mcpservers_quand_il_manque() {
        // Fichier absent ou vide.
        let fresh: Value = serde_json::from_str(&added("")).unwrap();
        assert_eq!(fresh["mcpServers"]["McpHub"], hub_entry());
        // `mcpServers` vide, objet racine vide, racine sans `mcpServers`, tout sur une ligne.
        for text in [
            "{\n  \"mcpServers\": {}\n}\n",
            "{}",
            "{ }",
            "{\n  \"numStartups\": 12,\n  \"projects\": { \"/tmp/a\": { \"mcpServers\": {} } }\n}",
            "{\"a\":1,\"mcpServers\":{\"other\":{\"url\":\"https://example.com/mcp\"}}}",
        ] {
            let new_text = added(text);
            let before: Value = serde_json::from_str(text).unwrap();
            let after: Value = serde_json::from_str(&new_text).unwrap();
            assert_eq!(after["mcpServers"]["McpHub"], hub_entry(), "{}", text);
            // Rien d'autre n'a changé.
            let mut without = after.clone();
            without["mcpServers"]
                .as_object_mut()
                .unwrap()
                .remove("McpHub");
            let mut expected = before.clone();
            if expected.get("mcpServers").is_none() {
                expected["mcpServers"] = serde_json::json!({});
            }
            assert_eq!(without, expected, "{}", text);
        }
    }

    #[test]
    fn setup_n_ajoute_rien_quand_mcphub_est_deja_branche() {
        let already = |text: &str| match connect_config(text, &hub_entry(), 24680).unwrap() {
            Connect::Already(path) => path,
            Connect::Add(new_text) => panic!("added again: {}", new_text),
        };
        // Par le client, par le binaire seul, par l'adresse du démon, par un pont, par son nom,
        // ou dans un projet de Claude Code.
        assert_eq!(
            already(r#"{"mcpServers":{"hub":{"command":"/x/McpHub","args":["client"]}}}"#),
            "mcpServers.hub"
        );
        assert_eq!(
            already(r#"{"mcpServers":{"hub":{"command":"C:\\bin\\mcphub.exe","args":["stdio"]}}}"#),
            "mcpServers.hub"
        );
        assert_eq!(
            already(r#"{"mcpServers":{"hub":{"url":"http://127.0.0.1:24680/mcp"}}}"#),
            "mcpServers.hub"
        );
        assert_eq!(
            already(r#"{"mcpServers":{"hub":{"url":"http://localhost:24680"}}}"#),
            "mcpServers.hub"
        );
        assert_eq!(
            already(
                r#"{"mcpServers":{"hub":{"command":"npx","args":["mcp-remote","http://127.0.0.1:24680/sse"]}}}"#
            ),
            "mcpServers.hub"
        );
        assert_eq!(
            already(r#"{"mcpServers":{"mcphub":{"command":"something"}}}"#),
            "mcpServers.mcphub"
        );
        // Un autre serveur local, un autre port, une autre machine, une entrée désactivée, ou une
        // entrée propre à un seul projet de Claude Code : McpHub est ajouté pour l'utilisateur.
        for text in [
            r#"{"mcpServers":{"hub":{"url":"http://127.0.0.1:24680/sse","disabled":true}}}"#,
            r#"{"mcpServers":{"old":{"command":"/x/McpHub","args":["client"],"disabled":true}}}"#,
            r#"{"projects":{"/tmp/a":{"mcpServers":{"mcphub":{"url":"http://127.0.0.1:24680/mcp"}}}}}"#,
            r#"{"mcpServers":{"a":{"url":"http://127.0.0.1:8080/mcp"}}}"#,
            r#"{"mcpServers":{"a":{"url":"http://127.0.0.1:246800/mcp"}}}"#,
            r#"{"mcpServers":{"a":{"url":"https://example.com:24680/mcp"}}}"#,
            r#"{"mcpServers":{"a":{"command":"node","args":["/x/server.js"]}}}"#,
        ] {
            assert!(added(text).contains("\"McpHub\""), "{}", text);
        }
    }

    #[test]
    fn setup_garde_les_fins_de_ligne_et_la_marque_d_ordre_d_octets() {
        let crlf = added("{\r\n  \"mcpServers\": {\r\n    \"other\": {}\r\n  }\r\n}\r\n");
        assert!(!crlf.replace("\r\n", "").contains('\n'), "{:?}", crlf);
        assert!(crlf.contains("{\r\n    \"McpHub\": {\r\n"), "{:?}", crlf);
        let empty = added("{\r\n  \"mcpServers\": {}\r\n}\r\n");
        assert!(!empty.replace("\r\n", "").contains('\n'), "{:?}", empty);
        let bom = added("\u{feff}{\n  \"mcpServers\": {}\n}\n");
        assert!(bom.starts_with("\u{feff}{\n"), "{:?}", bom);
        let parsed: Value = serde_json::from_str(bom.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(parsed["mcpServers"]["McpHub"], hub_entry());
        assert_eq!(
            connect_config(
                "\u{feff}{\"mcpServers\":{\"McpHub\":{}}}",
                &hub_entry(),
                24680
            )
            .unwrap(),
            Connect::Already("mcpServers.McpHub".into())
        );
    }

    #[test]
    fn setup_refuse_une_config_qu_il_ne_comprend_pas() {
        for text in [
            "[]",
            "{\"mcpServers\": []}",
            "{\"mcpServers\": \"x\"}",
            "{ not json",
            // Des commentaires (JSONC) : refusé, plutôt que réécrit de travers.
            "{\n  // mes serveurs\n  \"mcpServers\": {}\n}",
        ] {
            assert!(
                connect_config(text, &hub_entry(), 24680).is_err(),
                "{}",
                text
            );
        }
    }
    #[test]
    fn un_plugin_local_de_cursor_qui_lance_le_client_par_node_est_signale() {
        let home =
            std::env::temp_dir().join(format!("mcphub-client-cursor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let local = home.join(".cursor").join("plugins").join("local");
        let write = |plugin: &str, config: Value| {
            let dir = local.join(plugin);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("mcp.json"), config.to_string()).unwrap();
        };
        // Sans dossier de plugins : rien, et pas d'erreur.
        assert!(cursor_plugin_configs(&home).is_empty());
        write(
            "ancien",
            json!({"mcpServers": {"McpHub": {
                "command": "/usr/local/bin/node",
                "args": ["/nulle/part/McpHub/client/index.js"]
            }}}),
        );
        write(
            "a-jour",
            json!({"mcpServers": {"McpHub": {"command": HUB, "args": ["client"]}}}),
        );
        write(
            "autre",
            json!({"mcpServers": {"x": {"command": "node", "args": ["/nulle/part/autre/index.js"]}}}),
        );
        // Un plugin sans mcp.json n'est pas une config.
        std::fs::create_dir_all(local.join("sans-serveur")).unwrap();

        let configs = cursor_plugin_configs(&home);
        assert_eq!(configs.len(), 3);
        let legacy = legacy_among(configs);
        assert_eq!(legacy.len(), 1, "{:?}", legacy);
        assert!(legacy[0].starts_with("Cursor plugin ("), "{}", legacy[0]);
        assert!(
            legacy[0].contains(&format!("ancien{}mcp.json", std::path::MAIN_SEPARATOR)),
            "{}",
            legacy[0]
        );

        // Un plugin vrai dossier se réécrit ; un plugin lié (dossier ou fichier) non.
        assert!(!reached_through_link(
            &local.join("ancien").join("mcp.json")
        ));
        #[cfg(unix)]
        {
            let elsewhere = home.join("clone");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::fs::write(elsewhere.join("mcp.json"), "{}").unwrap();
            std::os::unix::fs::symlink(&elsewhere, local.join("lie")).unwrap();
            assert!(reached_through_link(&local.join("lie").join("mcp.json")));
            std::os::unix::fs::symlink(
                elsewhere.join("mcp.json"),
                local.join("sans-serveur").join("mcp.json"),
            )
            .unwrap();
            assert!(reached_through_link(
                &local.join("sans-serveur").join("mcp.json")
            ));
        }

        // La même réécriture que pour une config d'agent répare le plugin.
        let text = std::fs::read_to_string(local.join("ancien").join("mcp.json")).unwrap();
        let rewrite = rewrite_config(&text, HUB).unwrap();
        let repaired: Value = serde_json::from_str(&rewrite.text.unwrap()).unwrap();
        assert_eq!(
            entry_kind(&repaired["mcpServers"]["McpHub"]),
            EntryKind::Current
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
