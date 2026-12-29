//! Project policy, workspace routing, server ownership, and pinned argument enforcement.
//!
//! Direct port of `client/index.js` lines 149-565 and 1370-1617.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

#[derive(Debug, Clone)]
struct AliasPinSpec {
    alias: &'static str,
    label: &'static str,
    servers: &'static [&'static str],
    argument: &'static str,
    tools: Option<&'static [&'static str]>,
}

const ALIAS_PINS: &[AliasPinSpec] = &[
    AliasPinSpec {
        alias: "supabaseProjectId",
        label: "Supabase project",
        servers: &["supabase"],
        argument: "project_id",
        tools: None,
    },
    AliasPinSpec {
        alias: "appStoreAppId",
        label: "App Store app",
        servers: &["app-store-connect", "appstore-operator"],
        argument: "appId",
        tools: None,
    },
    AliasPinSpec {
        alias: "cloudflareProject",
        label: "Cloudflare project",
        servers: &["cf-orchestrator"],
        argument: "cf_project_name",
        tools: Some(&["add_project"]),
    },
];

/// Normalizes a server or tool name identically to the daemon (lowercase, strip `-`, `_`, space).
pub fn server_key(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Normalizes an argument name (`project_id`, `projectId`, `Project-ID` -> `projectid`).
pub fn argument_key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Normalizes a path string lexically (resolving `.` and `..`) without touching the filesystem.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Canonical directory comparison key matching `directoryKey` in `client/index.js` and the daemon:
/// resolves symlinks on the longest existing ancestor, strips trailing separators, and lowercases
/// on macOS and Windows (case-insensitive filesystems).
pub fn directory_key(raw: &str) -> String {
    let normalized = lexical_normalize(Path::new(raw));
    let mut existing = normalized.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let resolved = loop {
        match std::fs::canonicalize(&existing) {
            Ok(mut real) => {
                for segment in rest.into_iter().rev() {
                    real.push(segment);
                }
                break real;
            }
            Err(_) => {
                let Some(parent) = existing.parent() else {
                    break normalized;
                };
                if parent == existing {
                    break normalized;
                }
                if let Some(name) = existing.file_name() {
                    rest.push(name.to_os_string());
                }
                existing = parent.to_path_buf();
            }
        }
    };

    let mut text = resolved.to_string_lossy().to_string();
    // Strip Windows verbatim prefix `\\?\` if `canonicalize` added it so comparisons stay consistent.
    if let Some(stripped) = text.strip_prefix(r"\\?\") {
        text = stripped.to_string();
    }
    while text.len() > 1 && (text.ends_with('/') || text.ends_with('\\')) {
        // Keep drive root like `C:\`.
        if cfg!(windows) && text.len() == 3 && text.as_bytes()[1] == b':' {
            break;
        }
        text.pop();
    }
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        text.to_lowercase()
    } else {
        text
    }
}

/// Checks whether `candidate` is `workspace` itself or nested inside `workspace`.
pub fn inside_workspace(candidate: &str, workspace: &str) -> bool {
    let target = directory_key(candidate);
    let root = directory_key(workspace);
    if target == root {
        return true;
    }
    let sep = std::path::MAIN_SEPARATOR;
    let prefix = if root.ends_with(sep) {
        root
    } else {
        format!("{root}{sep}")
    };
    target.starts_with(&prefix)
}

#[derive(Debug, Clone)]
pub struct ProjectPin {
    pub argument: String,
    pub key: String,
    pub value: Option<Value>,
    pub declared: bool,
    pub source: String,
    pub alias: Option<&'static str>,
    pub label: Option<&'static str>,
    pub tools: Option<&'static [&'static str]>,
}

#[derive(Debug, Clone)]
pub struct ServerPins {
    pub server: String,
    pub pins: Vec<ProjectPin>,
}

#[derive(Debug, Clone)]
pub struct ProjectConfig {
    pub policy_digest: [u8; 32],
    pub raw: Value,
    pub workspaces: Vec<String>,
    pub allowed_servers: Vec<String>,
    pub owned_servers: Vec<String>,
    pub shared_servers: Vec<String>,
    pub credential_servers: Vec<String>,
    pub tenant: Option<String>,
    pub aliases: Map<String, Value>,
    pub pins_by_server: HashMap<String, ServerPins>,
}

/// Live-reloading holder for `projects.json` and `config.json` tenant-open servers.
#[derive(Debug)]
pub struct ProjectsState {
    projects_path: PathBuf,
    hub_config_path: PathBuf,
    tenants_dir: PathBuf,
    projects: Vec<(String, ProjectConfig)>,
    server_owners: HashMap<String, String>,
    projects_fingerprint: Option<String>,
    tenant_open_servers: HashSet<String>,
    hub_config_fingerprint: Option<String>,
}

impl ProjectsState {
    pub fn new(projects_path: PathBuf, hub_config_path: PathBuf, tenants_dir: PathBuf) -> Self {
        Self {
            projects_path,
            hub_config_path,
            tenants_dir,
            projects: Vec::new(),
            server_owners: HashMap::new(),
            projects_fingerprint: None,
            tenant_open_servers: HashSet::new(),
            hub_config_fingerprint: None,
        }
    }

    pub fn server_owner(&self, server: &str) -> Option<&str> {
        self.server_owners
            .get(&server_key(server))
            .map(String::as_str)
    }

    /// Reloads `config.json` (for tenant-open servers) and `projects.json` when mtime/size changed.
    pub fn refresh(&mut self) -> Result<(), String> {
        self.refresh_tenant_open_servers();
        let fingerprint = read_fingerprint(&self.projects_path).map_err(|err| {
            format!(
                "Invalid McpHub projects file {}: {err}",
                self.projects_path.display()
            )
        })?;
        if self.projects_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            return Ok(());
        }
        let (raw, ordered_raw) = if fingerprint == "absent" {
            (json!({ "projects": {} }), None)
        } else {
            let text = std::fs::read_to_string(&self.projects_path).map_err(|err| {
                format!(
                    "Invalid McpHub projects file {}: {err}",
                    self.projects_path.display()
                )
            })?;
            let val = serde_json::from_str::<Value>(&text).map_err(|err| {
                format!(
                    "Invalid McpHub projects file {}: {err}",
                    self.projects_path.display()
                )
            })?;
            let ordered = super::ordered_json::OrderedValue::parse(&text).ok();
            (val, ordered)
        };
        let ordered_projects = ordered_raw
            .as_ref()
            .and_then(|v| v.get("projects"))
            .and_then(super::ordered_json::OrderedValue::as_object);
        let projects_obj = raw
            .get("projects")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let project_names: Vec<String> = match ordered_projects {
            Some(entries) => entries.iter().map(|(k, _)| k.clone()).collect(),
            None => projects_obj.keys().cloned().collect(),
        };

        let mut owners = HashMap::new();
        let mut parsed = Vec::with_capacity(project_names.len());

        for name in project_names {
            let Some(entry) = projects_obj.get(&name).cloned() else {
                continue;
            };
            let ordered_entry = ordered_projects
                .and_then(|entries| entries.iter().find(|(k, _)| k == &name))
                .map(|(_, v)| v);
            let owned = match entry.get("ownedServers") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect(),
                Some(_) => {
                    return Err(format!(
                        "Invalid McpHub projects file {}: \"{name}\".ownedServers must be an array.",
                        self.projects_path.display()
                    ));
                }
            };
            for server in &owned {
                let key = server_key(server);
                if let Some(previous) = owners.get(&key) {
                    return Err(format!(
                        "Invalid McpHub projects file {}: server \"{server}\" is owned by both \"{previous}\" and \"{name}\".",
                        self.projects_path.display()
                    ));
                }
                owners.insert(key, name.clone());
            }

            let pins_by_server =
                build_project_pins(&self.projects_path, &name, &entry, ordered_entry)?;
            let workspaces = string_array(entry.get("workspaces"));
            let allowed_servers = string_array(entry.get("allowedServers"));
            let shared_servers = string_array(entry.get("sharedServers"));
            let credential_servers = entry
                .get("credentials")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let tenant = entry
                .get("tenant")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let aliases = entry
                .get("aliases")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();

            // Bind delayed replies to the resolved rules without retaining caller arguments.
            use sha2::{Digest, Sha256};
            let policy_digest = Sha256::new()
                .chain_update(name.as_bytes())
                .chain_update([0])
                .chain_update(entry.to_string())
                .finalize()
                .into();
            parsed.push((
                name,
                ProjectConfig {
                    policy_digest,
                    raw: entry,
                    workspaces,
                    allowed_servers,
                    owned_servers: owned,
                    shared_servers,
                    credential_servers,
                    tenant,
                    aliases,
                    pins_by_server,
                },
            ));
        }

        self.projects = parsed;
        self.server_owners = owners;
        self.projects_fingerprint = Some(fingerprint);
        Ok(())
    }

    fn refresh_tenant_open_servers(&mut self) {
        let fingerprint =
            read_fingerprint(&self.hub_config_path).unwrap_or_else(|_| "absent".into());
        if self.hub_config_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            return;
        }
        let mut open = HashSet::new();
        if fingerprint != "absent" {
            if let Ok(text) = std::fs::read_to_string(&self.hub_config_path) {
                if let Ok(config) = serde_json::from_str::<Value>(&text) {
                    let servers = config
                        .get("mcpServers")
                        .or_else(|| config.get("servers"))
                        .unwrap_or(&config);
                    if let Some(map) = servers.as_object() {
                        for (name, entry) in map {
                            if let Some(obj) = entry.as_object() {
                                if obj.get("disabled").and_then(Value::as_bool) == Some(true) {
                                    continue;
                                }
                                let is_global = matches!(
                                    obj.get("scope").and_then(Value::as_str),
                                    Some("global" | "tenant")
                                );
                                let has_secret = entry.to_string().contains("${");
                                if is_global || has_secret {
                                    open.insert(name.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        self.tenant_open_servers = open;
        self.hub_config_fingerprint = Some(fingerprint);
    }

    pub fn assert_projects_present_for_tenants(&self) -> Result<(), String> {
        if self.projects_fingerprint.as_deref() != Some("absent") {
            return Ok(());
        }
        let Ok(entries) = std::fs::read_dir(&self.tenants_dir) else {
            return Ok(());
        };
        if entries.flatten().next().is_none() {
            return Ok(());
        }
        Err(format!(
            "McpHub projects file {} is missing while tenant accounts exist in {}: calls are refused until it is restored (backups *.avant-* next to it) or those tenants are removed (McpHub tenant rm).",
            self.projects_path.display(),
            self.tenants_dir.display()
        ))
    }

    /// Resolves `(project_name, project_config)` from `working_dir` (or process cwd) first, then
    /// explicit `project_name` when outside any workspace.
    pub fn resolve_project<'a>(
        &'a self,
        project_name: Option<&str>,
        working_dir: Option<&str>,
        process_cwd: &str,
    ) -> Result<Option<(&'a str, &'a ProjectConfig)>, String> {
        self.assert_projects_present_for_tenants()?;
        let candidate_raw = working_dir.filter(|s| !s.is_empty()).unwrap_or(process_cwd);
        let candidate = lexical_normalize(Path::new(candidate_raw))
            .to_string_lossy()
            .to_string();

        // Le dossier le plus précis l'emporte : un projet logé dans le dossier d'un autre garde ses
        // propres réglages (comme pour les tenants).
        if let Some((name, cfg)) = self
            .projects
            .iter()
            // À égalité, le premier projet déclaré garde la main (`max_by_key` prend le dernier).
            .rev()
            .filter_map(|(name, cfg)| {
                cfg.workspaces
                    .iter()
                    .filter(|ws| inside_workspace(&candidate, ws))
                    .map(|ws| directory_key(ws).len())
                    .max()
                    .map(|depth| (depth, name, cfg))
            })
            .max_by_key(|(depth, _, _)| *depth)
            .map(|(_, name, cfg)| (name, cfg))
        {
            if let Some(asked) = project_name.filter(|s| !s.is_empty()) {
                if asked != name {
                    return Err(format!(
                        "Project \"{asked}\" refused: {candidate} belongs to project \"{name}\". Omit project, or pass working_dir inside \"{asked}\"."
                    ));
                }
            }
            return Ok(Some((name.as_str(), cfg)));
        }

        if let Some(asked) = project_name.filter(|s| !s.is_empty()) {
            if let Some((name, cfg)) = self.projects.iter().find(|(n, _)| n == asked) {
                return Ok(Some((name.as_str(), cfg)));
            }
        }
        Ok(None)
    }

    pub fn allows_every_server(&self, cfg: &ProjectConfig) -> bool {
        cfg.tenant.is_none() && cfg.allowed_servers.iter().any(|s| s == "*")
    }

    pub fn allowed_servers_of(&self, cfg: &ProjectConfig) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut push = |name: &str| {
            if seen.insert(name.to_string()) {
                out.push(name.to_string());
            }
        };
        if cfg.tenant.is_some() {
            for s in &cfg.credential_servers {
                push(s);
            }
            for s in &cfg.shared_servers {
                push(s);
            }
            let mut open: Vec<&String> = self.tenant_open_servers.iter().collect();
            open.sort();
            for s in open {
                push(s);
            }
            for s in &cfg.owned_servers {
                push(s);
            }
        } else {
            for s in &cfg.allowed_servers {
                push(s);
            }
            for s in &cfg.owned_servers {
                push(s);
            }
        }
        out
    }

    pub fn project_allows(&self, cfg: &ProjectConfig, server: &str) -> bool {
        if self.allows_every_server(cfg) {
            return true;
        }
        let target = server_key(server);
        self.allowed_servers_of(cfg)
            .iter()
            .any(|allowed| server_key(allowed) == target)
    }

    /// A server listed in `ownedServers` only responds when `working_dir` is explicitly inside
    /// its owner project's workspace.
    pub fn owner_allows(&self, server: &str, working_dir: Option<&str>, process_cwd: &str) -> bool {
        let Some(owner) = self.server_owners.get(&server_key(server)) else {
            return true;
        };
        let Some(wd) = working_dir.filter(|s| !s.is_empty()) else {
            return false;
        };
        matches!(
            self.resolve_project(None, Some(wd), process_cwd),
            Ok(Some((resolved, _))) if resolved == owner
        )
    }

    pub fn assert_ownership(
        &self,
        server: &str,
        working_dir: Option<&str>,
        process_cwd: &str,
    ) -> Result<(), String> {
        if self.owner_allows(server, working_dir, process_cwd) {
            return Ok(());
        }
        let owner = self
            .server_owners
            .get(&server_key(server))
            .map(String::as_str)
            .unwrap_or("");
        Err(format!(
            "Server \"{server}\" belongs to project \"{owner}\": it only answers when working_dir is inside that project's workspace."
        ))
    }

    pub fn is_server_visible(
        &self,
        project_cfg: Option<&ProjectConfig>,
        server: &str,
        working_dir: Option<&str>,
        process_cwd: &str,
    ) -> bool {
        let allowed = match project_cfg {
            Some(cfg) => self.project_allows(cfg, server),
            None => true,
        };
        allowed && self.owner_allows(server, working_dir, process_cwd)
    }

    // A fleet may register new services without enumerating their names. Resolve the real
    // directory again so symlinks and more specific, nested projects keep their boundaries.
    fn check_fleet_registration(
        &self,
        project: &str,
        args: &Value,
        registry: &Path,
    ) -> Result<(), String> {
        let field = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty() && value.trim() == *value)
                .ok_or_else(|| format!("Cloudflare registration requires {key}."))
        };
        let name = field("name")?;
        let target = field("cf_project_name")?;
        let directory = |raw: &str| {
            let path = Path::new(raw);
            if path.is_absolute() && path.is_dir() {
                return path.canonicalize().map_err(|e| e.to_string());
            }
            Err("Cloudflare registration requires an existing absolute directory.".to_string())
        };
        let cwd = directory(field("cwd")?)?;
        let real = cwd.to_str().ok_or("Expected a UTF-8 project directory.")?;
        if self
            .resolve_project(None, Some(real), "")?
            .map(|(key, _)| key)
            != Some(project)
        {
            return Err(format!(
                "Cloudflare registration outside project {project} refused."
            ));
        }
        let bytes = match std::fs::read(registry) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("Cannot check Cloudflare registry: {e}")),
        };
        let registry: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let entries = registry
            .get("projects")
            .and_then(Value::as_object)
            .ok_or("Invalid Cloudflare project registry.")?;
        for (key, entry) in entries {
            let destination = entry.get("cf_project_name").and_then(Value::as_str);
            if !key.eq_ignore_ascii_case(name)
                && !destination.is_some_and(|value| value.eq_ignore_ascii_case(target))
            {
                continue;
            }
            if key != name
                || destination != Some(target)
                || entry.get("tenant").is_some_and(|v| !v.is_null())
                || entry
                    .get("cwd")
                    .and_then(Value::as_str)
                    .and_then(|raw| directory(raw).ok())
                    .as_ref()
                    != Some(&cwd)
                || entry.get("type") != args.get("type")
                || args.get("account_id") != entry.get("account_id")
            {
                return Err("Cloudflare registration conflicts with an existing project.".into());
            }
        }
        Ok(())
    }

    pub fn enforce_project_policy(
        &self,
        project: Option<(&str, &ProjectConfig)>,
        server: &str,
        tool: &str,
        args: &Value,
        working_dir: Option<&str>,
        process_cwd: &str,
    ) -> Result<(), String> {
        self.assert_ownership(server, working_dir, process_cwd)?;
        let Some((project_name, cfg)) = project else {
            return Ok(());
        };
        if !self.project_allows(cfg, server) {
            return Err(format!(
                "Server \"{server}\" is not allowed for project \"{project_name}\"."
            ));
        }
        // The daemon passes null only to recheck access to an existing job by digest.
        if !args.is_null()
            && workspace_registration(&cfg.raw)
            && server_key(server) == "cforchestrator"
            && server_key(tool) == "addproject"
        {
            let registry = crate::tenant::cf_orchestrator_path()
                .ok_or("Cannot locate Cloudflare project registry.")?;
            self.check_fleet_registration(project_name, args, &registry)?;
        }
        if let Some(server_pins) = cfg.pins_by_server.get(&server_key(server)) {
            let tool_k = server_key(tool);
            for pin in &server_pins.pins {
                if let Some(tools) = pin.tools {
                    if !tools.iter().any(|name| server_key(name) == tool_k) {
                        continue;
                    }
                }
                if let Some((found_name, found_val)) = pinned_mismatch(args, pin) {
                    return Err(pin_refusal(
                        &self.projects_path,
                        pin,
                        Some((&found_name, &found_val)),
                        Some(server),
                        project_name,
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn pinned_argument_keys(&self, cfg: Option<&ProjectConfig>, server: &str) -> Vec<String> {
        let Some(cfg) = cfg else {
            return Vec::new();
        };
        cfg.pins_by_server
            .get(&server_key(server))
            .map(|sp| sp.pins.iter().map(|p| p.key.clone()).collect())
            .unwrap_or_default()
    }

    /// Returns declared pinned `(argument, value)` pairs for `(server, tool)` that are missing
    /// from `args`. Never returns an argument whose normalized key is already present in `args`
    /// (so an explicit mismatched value is still refused by `enforce_project_policy`).
    pub fn missing_pinned_args(
        &self,
        project: Option<(&str, &ProjectConfig)>,
        server: &str,
        tool: &str,
        args: &Map<String, Value>,
    ) -> Vec<(String, Value)> {
        let Some((_, cfg)) = project else {
            return Vec::new();
        };
        let Some(server_pins) = cfg.pins_by_server.get(&server_key(server)) else {
            return Vec::new();
        };
        let tool_k = server_key(tool);
        let present: HashSet<String> = args.keys().map(|k| argument_key(k)).collect();
        let mut missing = Vec::new();
        for pin in &server_pins.pins {
            if !pin.declared {
                continue;
            }
            let Some(val) = &pin.value else {
                continue;
            };
            if let Some(tools) = pin.tools {
                if !tools.iter().any(|name| server_key(name) == tool_k) {
                    continue;
                }
            }
            if !present.contains(&pin.key) {
                // Several allowed values: the caller has to name one, nothing is guessed.
                match val {
                    Value::Array(choices) if choices.len() == 1 => {
                        missing.push((pin.argument.clone(), choices[0].clone()));
                    }
                    Value::Array(_) => {}
                    _ => missing.push((pin.argument.clone(), val.clone())),
                }
            }
        }
        missing
    }

    pub fn tenant_of(
        &self,
        working_dir: Option<&str>,
        process_cwd: &str,
    ) -> Result<Option<String>, String> {
        let resolved = self.resolve_project(None, working_dir, process_cwd)?;
        Ok(resolved.and_then(|(_, cfg)| cfg.tenant.clone()))
    }

    /// Builds the `policy` object sent to `mcphub_run` on the daemon.
    pub fn run_policy_for(
        &self,
        project: Option<(&str, &ProjectConfig)>,
        working_dir: Option<&str>,
        process_cwd: &str,
        refuses_arguments: bool,
    ) -> Option<Value> {
        let denied: Vec<String> = self
            .projects
            .iter()
            .flat_map(|(_, cfg)| cfg.owned_servers.iter())
            .filter(|server| !self.owner_allows(server, working_dir, process_cwd))
            .cloned()
            .collect();

        let Some((project_name, cfg)) = project else {
            return if denied.is_empty() {
                None
            } else {
                Some(json!({ "denied_servers": denied }))
            };
        };

        let mut pinned_map = Map::new();
        let mut refused_map = Map::new();

        for sp in cfg.pins_by_server.values() {
            let mut p_entries = Map::new();
            let mut r_entries = Vec::new();
            for pin in &sp.pins {
                if pin.declared {
                    if let Some(val) = &pin.value {
                        p_entries.insert(pin.argument.clone(), val.clone());
                    }
                } else if refuses_arguments {
                    let mut entry = Map::new();
                    entry.insert("argument".to_string(), Value::String(pin.argument.clone()));
                    if let Some(tools) = pin.tools {
                        entry.insert(
                            "tools".to_string(),
                            Value::Array(
                                tools
                                    .iter()
                                    .map(|t| Value::String((*t).to_string()))
                                    .collect(),
                            ),
                        );
                    }
                    entry.insert(
                        "message".to_string(),
                        Value::String(pin_refusal(
                            &self.projects_path,
                            pin,
                            None,
                            None,
                            project_name,
                        )),
                    );
                    r_entries.push(Value::Object(entry));
                } else if pin.tools.is_none() {
                    p_entries.insert(pin.argument.clone(), Value::Null);
                }
            }
            if !p_entries.is_empty() {
                pinned_map.insert(sp.server.clone(), Value::Object(p_entries));
            }
            if !r_entries.is_empty() {
                refused_map.insert(sp.server.clone(), Value::Array(r_entries));
            }
        }

        let mut policy = Map::new();
        if !self.allows_every_server(cfg) {
            let allowed: Vec<Value> = self
                .allowed_servers_of(cfg)
                .into_iter()
                .filter(|server| self.owner_allows(server, working_dir, process_cwd))
                .map(Value::String)
                .collect();
            policy.insert("allowed_servers".to_string(), Value::Array(allowed));
        }
        if !denied.is_empty() {
            policy.insert(
                "denied_servers".to_string(),
                Value::Array(denied.into_iter().map(Value::String).collect()),
            );
        }
        if !pinned_map.is_empty() {
            policy.insert("pinned_args".to_string(), Value::Object(pinned_map));
        }
        if !refused_map.is_empty() {
            policy.insert("refused_args".to_string(), Value::Object(refused_map));
        }
        Some(Value::Object(policy))
    }

    /// Optional pre-pagination restriction. The response is still independently filtered.
    pub fn category_scope(
        &self,
        cfg: Option<&ProjectConfig>,
        working_dir: Option<&str>,
        cwd: &str,
    ) -> Value {
        let allow = cfg.filter(|c| !self.allows_every_server(c)).map(|c| {
            self.allowed_servers_of(c)
                .iter()
                .map(|name| server_key(name))
                .collect::<Vec<_>>()
        });
        let deny: Vec<_> = self
            .server_owners
            .keys()
            .filter(|name| !self.owner_allows(name, working_dir, cwd))
            .collect();
        serde_json::json!({"allow":allow,"deny":deny})
    }

    /// Filters a `mcphub_search` JSON payload to only include servers visible in the current
    /// workspace/project.
    pub fn filter_search_result(
        &self,
        result: Value,
        project: Option<(&str, &ProjectConfig)>,
        working_dir: Option<&str>,
        process_cwd: &str,
    ) -> Value {
        let is_err = result.get("isError").and_then(Value::as_bool) == Some(true);
        if is_err || (project.is_none() && self.server_owners.is_empty()) {
            return result;
        }
        let text = super::shaping::extract_text(&result);
        let Ok(mut payload) = serde_json::from_str::<Value>(&text) else {
            return super::shaping::text_result(
                "McpHub search returned an unreadable payload; results withheld by the project policy.",
                true,
            );
        };
        let cfg = project.map(|(_, c)| c);
        if let Some(obj) = payload.as_object_mut() {
            if let Some(arr) = obj.get_mut("results").and_then(Value::as_array_mut) {
                arr.retain(|item| {
                    item.get("server")
                        .and_then(Value::as_str)
                        .is_some_and(|s| self.is_server_visible(cfg, s, working_dir, process_cwd))
                });
            }
            if let Some(arr) = obj
                .get_mut("available_servers")
                .and_then(Value::as_array_mut)
            {
                arr.retain(|item| {
                    item.as_str()
                        .is_some_and(|s| self.is_server_visible(cfg, s, working_dir, process_cwd))
                });
            }
            if let Some(arr) = obj.get_mut("servers").and_then(Value::as_array_mut) {
                arr.retain(|item| {
                    item.get("server")
                        .and_then(Value::as_str)
                        .is_some_and(|s| self.is_server_visible(cfg, s, working_dir, process_cwd))
                });
            }
            if let Some((project_name, project_cfg)) = project {
                let mut proj_meta = Map::new();
                proj_meta.insert("name".to_string(), Value::String(project_name.to_string()));
                if let Some(aliases) = project_cfg.raw.get("aliases") {
                    proj_meta.insert("aliases".to_string(), aliases.clone());
                }
                proj_meta.insert("policy".to_string(), Value::String("enforced".to_string()));
                obj.insert("project".to_string(), Value::Object(proj_meta));
            }
        }
        super::shaping::text_result(payload.to_string(), false)
    }
}

fn read_fingerprint(path: &Path) -> Result<String, std::io::Error> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            Ok(format!("{mtime}:{}", meta.len()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok("absent".to_string()),
        Err(err) => Err(err),
    }
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn workspace_registration(entry: &Value) -> bool {
    entry.get("cloudflareRegistration").and_then(Value::as_str) == Some("workspace")
        && entry.get("tenant").is_none_or(Value::is_null)
        && entry.pointer("/aliases/cloudflareProject").is_none()
}

fn build_project_pins(
    projects_path: &Path,
    project_name: &str,
    entry: &Value,
    ordered_entry: Option<&super::ordered_json::OrderedValue>,
) -> Result<HashMap<String, ServerPins>, String> {
    let invalid = |reason: String| {
        format!(
            "Invalid McpHub projects file {}: \"{project_name}\".pinnedArgs {reason}",
            projects_path.display()
        )
    };
    let mut servers: HashMap<String, ServerPins> = HashMap::new();

    if let Some(declared) = entry.get("pinnedArgs") {
        let Some(declared_obj) = declared.as_object() else {
            return Err(invalid(
                "must be an object of { \"server\": { \"argument\": value } }.".to_string(),
            ));
        };
        let ordered_declared = ordered_entry
            .and_then(|e| e.get("pinnedArgs"))
            .and_then(super::ordered_json::OrderedValue::as_object);
        let server_names: Vec<&String> = match ordered_declared {
            Some(entries) => entries.iter().map(|(k, _)| k).collect(),
            None => declared_obj.keys().collect(),
        };
        for server in server_names {
            let Some(pinned) = declared_obj.get(server) else {
                continue;
            };
            let s_key = server_key(server);
            let Some(pinned_obj) = pinned.as_object() else {
                return Err(invalid(format!(
                    "must map server \"{server}\" to an object of {{ \"argument\": value }}."
                )));
            };
            if s_key.is_empty() {
                return Err(invalid(format!(
                    "must map server \"{server}\" to an object of {{ \"argument\": value }}."
                )));
            }
            if servers.contains_key(&s_key) {
                return Err(invalid(format!(
                    "names server \"{server}\" twice (case, \"-\", \"_\" and spaces do not count)."
                )));
            }
            let ordered_pinned = ordered_declared
                .and_then(|entries| entries.iter().find(|(k, _)| k == server))
                .and_then(|(_, v)| v.as_object());
            let arg_names: Vec<&String> = match ordered_pinned {
                Some(entries) => entries.iter().map(|(k, _)| k).collect(),
                None => pinned_obj.keys().collect(),
            };
            let mut pins = Vec::new();
            for argument in arg_names {
                let Some(value) = pinned_obj.get(argument) else {
                    continue;
                };
                let a_key = argument_key(argument);
                if a_key.is_empty()
                    || !matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
                {
                    return Err(invalid(format!(
                        "must pin \"{server}\".\"{argument}\" to a string, a number or a boolean."
                    )));
                }
                if pins.iter().any(|p: &ProjectPin| p.key == a_key) {
                    return Err(invalid(format!(
                        "names argument \"{argument}\" of server \"{server}\" twice (case and separators do not count)."
                    )));
                }
                pins.push(ProjectPin {
                    argument: argument.clone(),
                    key: a_key,
                    value: Some(value.clone()),
                    declared: true,
                    source: format!("pinnedArgs.{server}.{argument}"),
                    alias: None,
                    label: None,
                    tools: None,
                });
            }
            servers.insert(
                s_key,
                ServerPins {
                    server: server.clone(),
                    pins,
                },
            );
        }
    }

    let aliases = entry.get("aliases").and_then(Value::as_object);
    for spec in ALIAS_PINS {
        if spec.alias == "cloudflareProject" && workspace_registration(entry) {
            // Explicit pinnedArgs were installed above and still apply.
            continue;
        }
        let val = aliases.and_then(|a| a.get(spec.alias)).cloned();
        let is_truthy = val.as_ref().is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            Value::Number(n) => n.as_f64() != Some(0.0),
            // A list means "one of these values"; an empty list declares nothing.
            Value::Array(items) => !items.is_empty(),
            _ => true,
        });
        for &server in spec.servers {
            let s_key = server_key(server);
            let entry = servers.entry(s_key).or_insert_with(|| ServerPins {
                server: server.to_string(),
                pins: Vec::new(),
            });
            let a_key = argument_key(spec.argument);
            if let Some(explicit) = entry.pins.iter().find(|p| p.key == a_key) {
                if is_truthy && explicit.value.as_ref() != val.as_ref() {
                    return Err(invalid(format!(
                        "pins \"{server}\".\"{}\" to {} while aliases.{} says {}: keep one of the two.",
                        explicit.argument,
                        explicit
                            .value
                            .as_ref()
                            .map(Value::to_string)
                            .unwrap_or_else(|| "undefined".to_string()),
                        spec.alias,
                        val.as_ref()
                            .map(Value::to_string)
                            .unwrap_or_else(|| "undefined".to_string()),
                    )));
                }
                continue;
            }
            entry.pins.push(ProjectPin {
                argument: spec.argument.to_string(),
                key: a_key,
                value: val.clone(),
                declared: is_truthy,
                source: format!("aliases.{}", spec.alias),
                alias: Some(spec.alias),
                label: Some(spec.label),
                tools: spec.tools,
            });
        }
    }

    Ok(servers)
}

/// True when `found` is the pinned value, or one of them when an alias lists several
/// (a client with two Cloudflare projects, for example).
pub fn pin_accepts(pinned: &Value, found: &Value) -> bool {
    match pinned {
        Value::Array(choices) if !found.is_array() => choices.contains(found),
        _ => pinned == found,
    }
}

fn pinned_mismatch(value: &Value, pin: &ProjectPin) -> Option<(String, Value)> {
    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(found) = pinned_mismatch(item, pin) {
                    return Some(found);
                }
            }
            None
        }
        Value::Object(map) => {
            for (name, child) in map {
                if argument_key(name) == pin.key && !child.is_null() {
                    let matches_pin =
                        pin.declared && pin.value.as_ref().is_some_and(|v| pin_accepts(v, child));
                    if !matches_pin {
                        return Some((name.clone(), child.clone()));
                    }
                }
                if let Some(found) = pinned_mismatch(child, pin) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn describe_value(value: &Value) -> String {
    let text = value.to_string();
    let kind = match value {
        Value::Null => "object",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let preview = if text.chars().count() > 80 {
        let cut: String = text.chars().take(80).collect();
        format!("{cut}…")
    } else {
        text
    };
    format!("{preview} ({kind})")
}

fn pin_refusal(
    projects_path: &Path,
    pin: &ProjectPin,
    found: Option<(&str, &Value)>,
    server: Option<&str>,
    project_name: &str,
) -> String {
    if !pin.declared {
        let label = pin.label.unwrap_or("value");
        let alias = pin.alias.unwrap_or("");
        return format!(
            "No {label} is declared for {project_name}: add aliases.{alias} to this project in {} (read again on the next call).",
            projects_path.display()
        );
    }
    let expected_val = pin.value.as_ref().unwrap_or(&Value::Null);
    let found_name = found.map(|(n, _)| n).unwrap_or(pin.argument.as_str());
    let fix = format!(
        "Pass {} or leave \"{found_name}\" out; the value comes from {} of this project in {}.",
        describe_value(expected_val),
        pin.source,
        projects_path.display()
    );
    if let Some(label) = pin.label {
        let expected_plain = match expected_val {
            Value::String(s) => s.clone(),
            Value::Array(choices) => format!(
                "one of {}",
                choices
                    .iter()
                    .map(|c| c
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| c.to_string()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            other => other.to_string(),
        };
        return format!("{label} mismatch for {project_name}: expected {expected_plain}. {fix}");
    }
    let server_name = server.unwrap_or("");
    let found_val = found.map(|(_, v)| v).unwrap_or(&Value::Null);
    format!(
        "Argument \"{found_name}\" of server \"{server_name}\" is pinned for project \"{project_name}\": got {}. {fix}",
        describe_value(found_val)
    )
}

/// Injects missing pinned arguments into `args` only when the tool's `inputSchema` declares a
/// matching property (exact normalized key). Uses the schema's exact property name so camelCase
/// and snake_case tools both accept the injected value.
pub fn inject_missing_pinned_args(
    args: &mut Map<String, Value>,
    missing: &[(String, Value)],
    schema: &super::ordered_json::OrderedValue,
) -> Vec<String> {
    let super::ordered_json::OrderedValue::Object(root) = schema else {
        return Vec::new();
    };
    let Some(super::ordered_json::OrderedValue::Object(props)) =
        root.iter().find(|(k, _)| k == "properties").map(|(_, v)| v)
    else {
        return Vec::new();
    };
    let mut injected = Vec::new();
    for (pin_arg, pin_val) in missing {
        let pin_k = argument_key(pin_arg);
        if let Some((prop_name, _)) = props.iter().find(|(k, _)| argument_key(k) == pin_k) {
            if !args.contains_key(prop_name) {
                args.insert(prop_name.clone(), pin_val.clone());
                injected.push(prop_name.clone());
            }
        }
    }
    injected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_boundary_and_pinned_args_enforcement() {
        let tmp = std::env::temp_dir().join(format!("mcphub-proj-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let acme = tmp.join("Acme");
        let acme2 = tmp.join("Acme2");
        let sub = acme.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&acme2).unwrap();

        assert!(inside_workspace(
            &sub.to_string_lossy(),
            &acme.to_string_lossy()
        ));
        assert!(!inside_workspace(
            &acme2.to_string_lossy(),
            &acme.to_string_lossy()
        ));

        let projects_path = tmp.join("projects.json");
        std::fs::write(
            &projects_path,
            json!({
                "projects": {
                    "acme": {
                        "workspaces": [acme.to_string_lossy()],
                        "allowedServers": ["supabase", "cf-orchestrator"],
                        "ownedServers": ["acme-crm"],
                        "aliases": { "supabaseProjectId": "proj-1" },
                        "pinnedArgs": { "stripe": { "account_id": "acct_1" } }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut state =
            ProjectsState::new(projects_path, tmp.join("config.json"), tmp.join("tenants"));
        state.refresh().unwrap();

        let cwd = tmp.to_string_lossy().to_string();
        assert!(!state.owner_allows("acme-crm", None, &cwd));
        assert!(state.owner_allows("acme-crm", Some(&sub.to_string_lossy()), &cwd));

        let resolved = state
            .resolve_project(None, Some(&sub.to_string_lossy()), &cwd)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.0, "acme");

        // Wrong nested project_id refused.
        let err = state
            .enforce_project_policy(
                Some(resolved),
                "supabase",
                "execute_sql",
                &json!({ "nested": { "projectId": "wrong" } }),
                Some(&sub.to_string_lossy()),
                &cwd,
            )
            .unwrap_err();
        assert!(err.contains("Supabase project mismatch for acme"));

        // Matching project_id accepted.
        assert!(state
            .enforce_project_policy(
                Some(resolved),
                "supabase",
                "execute_sql",
                &json!({ "project_id": "proj-1" }),
                Some(&sub.to_string_lossy()),
                &cwd,
            )
            .is_ok());

        // Disallowed server refused.
        let err = state
            .enforce_project_policy(
                Some(resolved),
                "github",
                "list_issues",
                &json!({}),
                Some(&sub.to_string_lossy()),
                &cwd,
            )
            .unwrap_err();
        assert!(err.contains("not allowed for project \"acme\""));

        // Missing declared pinned arg is auto-injected only when the tool schema declares it.
        let mut args = Map::new();
        let missing = state.missing_pinned_args(Some(resolved), "supabase", "list_tables", &args);
        assert_eq!(missing, vec![("project_id".to_string(), json!("proj-1"))]);
        let schema_with_prop: super::super::ordered_json::OrderedValue = serde_json::from_str(
            r#"{"type":"object","properties":{"projectId":{"type":"string"}}}"#,
        )
        .unwrap();
        let injected = inject_missing_pinned_args(&mut args, &missing, &schema_with_prop);
        assert_eq!(injected, vec!["projectId".to_string()]);
        assert_eq!(args.get("projectId"), Some(&json!("proj-1")));

        // Tool without that property in its schema receives nothing.
        let mut no_prop_args = Map::new();
        let schema_without_prop: super::super::ordered_json::OrderedValue =
            serde_json::from_str(r#"{"type":"object","properties":{"schemas":{"type":"array"}}}"#)
                .unwrap();
        let injected_none =
            inject_missing_pinned_args(&mut no_prop_args, &missing, &schema_without_prop);
        assert!(injected_none.is_empty());
        assert!(no_prop_args.is_empty());

        // Already-present key (even camelCase) is never listed as missing.
        let mut present_args = Map::new();
        present_args.insert("projectId".to_string(), json!("wrong"));
        assert!(state
            .missing_pinned_args(Some(resolved), "supabase", "list_tables", &present_args)
            .is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn nested_project_takes_its_own_folder() {
        let tmp = std::env::temp_dir().join(format!("mcphub-proj-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let client = tmp.join("Client");
        let site = client.join("infra").join("site");
        let other = client.join("apps");
        std::fs::create_dir_all(&site).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let projects_path = tmp.join("projects.json");
        std::fs::write(
            &projects_path,
            json!({
                "projects": {
                    "client": { "workspaces": [client.to_string_lossy()] },
                    "client-site": { "workspaces": [site.to_string_lossy()] }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut state =
            ProjectsState::new(projects_path, tmp.join("config.json"), tmp.join("tenants"));
        state.refresh().unwrap();
        let cwd = tmp.to_string_lossy().to_string();

        let inner = site.join("src").to_string_lossy().to_string();
        assert_eq!(
            state
                .resolve_project(None, Some(&inner), &cwd)
                .unwrap()
                .unwrap()
                .0,
            "client-site"
        );
        assert_eq!(
            state
                .resolve_project(Some("client-site"), Some(&inner), &cwd)
                .unwrap()
                .unwrap()
                .0,
            "client-site"
        );
        assert_eq!(
            state
                .resolve_project(None, Some(&other.to_string_lossy()), &cwd)
                .unwrap()
                .unwrap()
                .0,
            "client"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn alias_list_accepts_each_listed_value() {
        let tmp =
            std::env::temp_dir().join(format!("mcphub-proj-alias-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let client = tmp.join("Client");
        std::fs::create_dir_all(&client).unwrap();
        let projects_path = tmp.join("projects.json");
        std::fs::write(
            &projects_path,
            json!({
                "projects": {
                    "client": {
                        "workspaces": [client.to_string_lossy()],
                        "allowedServers": ["cf-orchestrator"],
                        "aliases": { "cloudflareProject": ["client", "client-site"] }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut state =
            ProjectsState::new(projects_path, tmp.join("config.json"), tmp.join("tenants"));
        state.refresh().unwrap();
        let cwd = tmp.to_string_lossy().to_string();
        let wd = client.to_string_lossy().to_string();
        let resolved = state.resolve_project(None, Some(&wd), &cwd).unwrap();

        for name in ["client", "client-site"] {
            assert!(state
                .enforce_project_policy(
                    resolved,
                    "cf-orchestrator",
                    "add_project",
                    &json!({ "cf_project_name": name }),
                    Some(&wd),
                    &cwd,
                )
                .is_ok());
        }
        let err = state
            .enforce_project_policy(
                resolved,
                "cf-orchestrator",
                "add_project",
                &json!({ "cf_project_name": "someone-else" }),
                Some(&wd),
                &cwd,
            )
            .unwrap_err();
        assert!(err.contains("expected one of client, client-site"), "{err}");

        // Nothing is guessed when several values are allowed.
        let missing =
            state.missing_pinned_args(resolved, "cf-orchestrator", "add_project", &Map::new());
        assert!(missing.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fleet_registration_checks_workspace_and_existing_destinations() {
        let root = std::env::temp_dir().join(format!("mcphub-fleet-{}", std::process::id()));
        let workspace = root.join("fleet");
        let nested = workspace.join("other");
        std::fs::create_dir_all(&nested).unwrap();
        let projects = root.join("projects.json");
        std::fs::write(
            &projects,
            json!({"projects":{
                "fleet":{"cloudflareRegistration":"workspace", "workspaces":[workspace],
                    "allowedServers":["cf-orchestrator"]},
                "other":{"workspaces":[nested], "allowedServers":["cf-orchestrator"]}
            }})
            .to_string(),
        )
        .unwrap();
        let mut state =
            ProjectsState::new(projects, root.join("config.json"), root.join("tenants"));
        state.refresh().unwrap();
        let fleet = state.resolve_project(None, workspace.to_str(), "").unwrap();
        let other = state.resolve_project(None, nested.to_str(), "").unwrap();
        let registry = root.join("registry.json");
        let args =
            json!({"name":"alpha","cf_project_name":"alpha-web","type":"workers","cwd":workspace});
        let check = |params: &Value| state.check_fleet_registration("fleet", params, &registry);
        let write_registry = |entry| {
            std::fs::write(&registry, json!({"projects":{"alpha":entry}}).to_string()).unwrap()
        };
        write_registry(args.clone());
        assert!(check(&args).is_ok());
        assert!(state
            .enforce_project_policy(
                fleet,
                "cf-orchestrator",
                "add_project",
                &Value::Null,
                workspace.to_str(),
                ""
            )
            .is_ok());
        let mut fresh = args.clone();
        fresh["name"] = json!("future");
        fresh["cf_project_name"] = json!("future-pages");
        assert!(check(&fresh).is_ok());
        for (key, value) in [
            ("name", json!("alpha")),
            ("cf_project_name", json!("alpha-web")),
            ("cwd", json!(nested)),
            ("cwd", json!(root)),
            ("cwd", json!(".")),
        ] {
            let mut conflict = fresh.clone();
            conflict[key] = value;
            assert!(check(&conflict).is_err());
        }
        #[cfg(unix)]
        {
            let link = workspace.join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            let mut escaped = fresh.clone();
            escaped["cwd"] = json!(link);
            assert!(check(&escaped).is_err());
        }
        let mut scoped = args.clone();
        scoped["account_id"] = json!("existing");
        write_registry(scoped.clone());
        assert!(check(&args).is_err());
        assert!(check(&scoped).is_ok());
        let mut client = args.clone();
        client["tenant"] = json!("isolated");
        write_registry(client);
        assert!(check(&args).is_err());
        std::fs::write(&registry, "invalid").unwrap();
        assert!(check(&fresh).is_err());
        let policy = state
            .run_policy_for(fleet, workspace.to_str(), "", true)
            .unwrap();
        assert!(policy.pointer("/refused_args/cf-orchestrator").is_none());
        assert!(policy.pointer("/pinned_args/cf-orchestrator").is_none());
        assert!(state
            .enforce_project_policy(
                other,
                "cf-orchestrator",
                "add_project",
                &fresh,
                nested.to_str(),
                ""
            )
            .is_err());
        assert!(state
            .enforce_project_policy(
                fleet,
                "CF_Orchestrator",
                "add-project",
                &json!({}),
                workspace.to_str(),
                ""
            )
            .is_err());
        assert!(!workspace_registration(
            &json!({"cloudflareRegistration":"workspace","tenant":"isolated"})
        ));
        assert!(!workspace_registration(
            &json!({"cloudflareRegistration":"workspace","aliases":{"cloudflareProject":"one"}})
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pin_accepts_single_value_and_list() {
        assert!(pin_accepts(&json!("a"), &json!("a")));
        assert!(!pin_accepts(&json!("a"), &json!("b")));
        assert!(pin_accepts(&json!(["a", "b"]), &json!("b")));
        assert!(!pin_accepts(&json!(["a", "b"]), &json!("c")));
        assert!(!pin_accepts(&json!(["a", "b"]), &json!(["a"])));
    }
}
