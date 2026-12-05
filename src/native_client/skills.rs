//! MCP Skills extension (SEP-2640) for the native Rust MCP client.
//!
//! Faithful port of `client/skills.js` combined with the SEP-2640 catalog rules
//! (`skills/list`, `skills/get`, `resources/list`, `resources/read`,
//! `resources/directory/read`, and `notifications/resources/list_changed`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use rmcp::model::{
    sha256_digest, GetSkillResult, JsonObject, ListResourcesResult, ListSkillsResult,
    ReadResourceDirectoryResult, ReadResourceResult, Resource, ResourceContents, Skill,
    SkillFrontmatter, SkillResource, SkillResources, Tool, DIRECTORY_MIME_TYPE,
};
use rmcp::ErrorData;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

/// Maximum number of skills served per MCP server (Claude Code displays at most 100).
pub const SERVED_SKILL_LIMIT: usize = 100;
/// Maximum number of files inside a single skill folder.
pub const SKILL_FILE_LIMIT: usize = 512;
/// Maximum total byte size of a single skill folder (16 MiB).
pub const SKILL_BYTE_LIMIT: u64 = 16 * 1024 * 1024;
/// Maximum skill name length under the Agent Skills specification.
const SKILL_NAME_MAX_LENGTH: usize = 64;
/// Folders scanned inside `agents_directory`, in precedence order (personal before vendor).
const SKILL_FOLDERS: [&str; 2] = ["skills", "vendor"];
/// Files stored by the McpHub engine at the root of a skill folder that are never served.
const ENGINE_FILES: [&str; 1] = ["skill.source.json"];
const SKILL_URI_PREFIX: &str = "skill://";
const RELOAD_DEBOUNCE_MS: u64 = 300;
const POLL_INTERVAL_MS: u64 = 5_000;
const FINGERPRINT_ENTRY_LIMIT: usize = 20_000;

/// Tool whose description carries the skill notice for apps that do not load skills on disk.
pub const SKILLS_TOOL_NAME: &str = "mcphub_call";
pub const SKILLS_TOOL_NOTE: &str = " Also serves the user's agent skills (playbooks, how-tos) this app does not load: server \"mcphub\", tool \"skills_list\" lists them, tool \"skill_read\" with arguments {\"name\":\"<skill>\"} reads one before a task it covers.";

/// Matches `clientTools` in `client/skills.js` and `tool_of_client` in `src/agents/coverage.rs`.
const CLIENT_TOOLS: [(&str, &str); 12] = [
    ("claude-code", "claude"),
    ("cursor", "cursor"),
    ("codex", "codex"),
    ("gemini", "gemini"),
    ("visual studio code", "copilot"),
    ("vscode", "copilot"),
    ("copilot", "copilot"),
    ("windsurf", "windsurf"),
    ("devin", "windsurf"),
    ("opencode", "opencode"),
    ("cline", "cline"),
    ("roo", "roo"),
];

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;
pub type OnChangedFn = Arc<dyn Fn() + Send + Sync>;

/// Relayed skills fetched from the daemon HTTP API (`/api/server-skills`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RelayedServerSkills {
    #[serde(default)]
    pub servers: Vec<RelayedServerEntry>,
    #[serde(default)]
    pub errors: Vec<RelayedServerError>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RelayedServerEntry {
    pub server: String,
    #[serde(default)]
    pub skills: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RelayedServerError {
    pub server: String,
    pub error: String,
}

/// Async relay to fetch server-shipped skills from the McpHub daemon.
pub trait ServerSkillsRelay: Send + Sync {
    fn list(&self) -> Pin<Box<dyn Future<Output = Result<RelayedServerSkills, String>> + Send>>;
    fn read_file(
        &self,
        server: String,
        uri: String,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
}

fn is_directory(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// Resolve the agents folder exactly like `src/agents/layout.rs` and `client/skills.js`:
/// `MCPHUB_AGENTS_DIR` -> `<hub>/agents` (if dir) -> `~/.MemoryPilot/agents` (if dir) -> `<hub>/agents`.
pub fn resolve_agents_directory(hub_directory: &Path, home_directory: &Path) -> PathBuf {
    if let Ok(custom) = std::env::var("MCPHUB_AGENTS_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let hub_agents = hub_directory.join("agents");
    let legacy_agents = home_directory.join(".MemoryPilot").join("agents");
    if !is_directory(&hub_agents) && is_directory(&legacy_agents) {
        legacy_agents
    } else {
        hub_agents
    }
}

/// Read `settings.agents.serveSkills` from `config.json` (with `MCPHUB_SERVE_SKILLS` override).
pub fn read_serve_skills_setting(
    hub_config_path: &Path,
    log: &dyn Fn(&str),
) -> Result<bool, String> {
    if let Ok(forced) = std::env::var("MCPHUB_SERVE_SKILLS") {
        if forced == "1" {
            return Ok(true);
        }
        if forced == "0" {
            return Ok(false);
        }
        if !forced.is_empty() {
            return Err(format!(
                "MCPHUB_SERVE_SKILLS=\"{forced}\" is invalid: use 1 or 0."
            ));
        }
    }
    let text = match fs::read_to_string(hub_config_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            log(&format!(
                "skills: not served, {} cannot be read: {err}",
                hub_config_path.display()
            ));
            return Ok(false);
        }
    };
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(val) => val,
        Err(err) => {
            log(&format!(
                "skills: not served, {} is not valid JSON: {err}",
                hub_config_path.display()
            ));
            return Ok(false);
        }
    };
    let serve_skills = parsed
        .get("settings")
        .and_then(|s| s.get("agents"))
        .and_then(|a| a.get("serveSkills"));
    match serve_skills {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => {
            log(&format!(
                "skills: not served, settings.agents.serveSkills in {} must be true or false.",
                hub_config_path.display()
            ));
            Ok(false)
        }
    }
}

/// Returns `true` if at least one enabled server in `config.json` has `"serveSkills": true`.
pub fn read_relays_server_skills(hub_config_path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(hub_config_path) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let servers = parsed
        .get("mcpServers")
        .or_else(|| parsed.get("servers"))
        .and_then(Value::as_object);
    let Some(servers) = servers else {
        return false;
    };
    servers.values().any(|entry| {
        entry.get("serveSkills").and_then(Value::as_bool) == Some(true)
            && entry.get("disabled").and_then(Value::as_bool) != Some(true)
    })
}

fn wired_tools(agents_directory: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(agents_directory.join(".manifest.json")) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    parsed
        .get("tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn sorted_dir_names(directory: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn has_skill_file(directory: &Path) -> bool {
    fs::metadata(directory.join("SKILL.md"))
        .map(|m| m.is_file())
        .unwrap_or(false)
}

fn count_skills(agents_directory: &Path) -> usize {
    let mut names = HashSet::new();
    for folder in SKILL_FOLDERS {
        let base = agents_directory.join(folder);
        for entry in sorted_dir_names(&base) {
            if entry.starts_with('.') {
                continue;
            }
            if has_skill_file(&base.join(&entry)) {
                names.insert(entry);
            }
        }
    }
    let mut count = names.len();
    let plugins = agents_directory.join("plugins");
    for plugin in sorted_dir_names(&plugins) {
        if plugin.starts_with('.') {
            continue;
        }
        let skills_dir = plugins.join(&plugin).join("skills");
        for entry in sorted_dir_names(&skills_dir) {
            if entry.starts_with('.') {
                continue;
            }
            if has_skill_file(&skills_dir.join(&entry)) {
                count += 1;
            }
        }
    }
    count
}

fn skills_to_announce(agents_directory: &Path, client: Option<&str>) -> usize {
    let name = client.unwrap_or("").trim().to_ascii_lowercase();
    if let Some((_, tool)) = CLIENT_TOOLS.iter().find(|(word, _)| name.contains(word)) {
        if wired_tools(agents_directory).iter().any(|t| t == tool) {
            return 0;
        }
    }
    count_skills(agents_directory)
}

/// Announcement line for apps that do not read agent skills from disk (e.g. Claude Desktop).
pub fn skills_notice(agents_directory: &Path, client: Option<&str>) -> Option<String> {
    let count = skills_to_announce(agents_directory, client);
    if count == 0 {
        return None;
    }
    let plural = if count == 1 { "" } else { "s" };
    Some(format!(
        "The user has {count} agent skill{plural} (playbooks) this app does not load by itself. List them: mcphub_call server \"mcphub\", tool \"skills_list\". Before a task one of them covers, read it: tool \"skill_read\", arguments {{\"name\":\"<skill>\"}}."
    ))
}

/// Append `SKILLS_TOOL_NOTE` to `mcphub_call` when the calling app does not read skills on disk.
pub fn announce_skills_in_tools(tools: &mut [Tool], agents_directory: &Path, client: Option<&str>) {
    if skills_to_announce(agents_directory, client) == 0 {
        return;
    }
    for tool in tools.iter_mut() {
        if tool.name == SKILLS_TOOL_NAME {
            let current = tool.description.as_deref().unwrap_or("");
            tool.description = Some(format!("{current}{SKILLS_TOOL_NOTE}").into());
        }
    }
}

/// Validates a skill folder name against the Agent Skills pattern `^[a-z0-9]+(?:-[a-z0-9]+)*$` (1..=64).
pub fn is_valid_skill_folder_name(name: &str) -> bool {
    if name.is_empty() || name.len() > SKILL_NAME_MAX_LENGTH {
        return false;
    }
    let bytes = name.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    let mut prev_hyphen = false;
    for &b in bytes {
        let ok = b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if !ok {
            return false;
        }
        if b == b'-' {
            if prev_hyphen {
                return false;
            }
            prev_hyphen = true;
        } else {
            prev_hyphen = false;
        }
    }
    true
}

fn is_valid_sha256_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_inside(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

fn regular_file_inside(root: &Path, path: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(path).ok()?;
    if is_inside(root, &resolved) && fs::metadata(&resolved).ok()?.is_file() {
        Some(resolved)
    } else {
        None
    }
}

fn is_engine_file(skill_dir: &Path, resolved_file: &Path) -> bool {
    ENGINE_FILES
        .iter()
        .any(|name| resolved_file == skill_dir.join(name))
}

struct WarningDeduper {
    last: HashSet<String>,
    current: HashSet<String>,
    log: LogFn,
}

impl WarningDeduper {
    fn new(log: LogFn) -> Self {
        Self {
            last: HashSet::new(),
            current: HashSet::new(),
            log,
        }
    }

    fn begin_cycle(&mut self) {
        self.current.clear();
    }

    fn finish_cycle(&mut self) {
        self.last = std::mem::take(&mut self.current);
    }

    fn warn(&mut self, path: &str, message: &str) {
        let line = format!("{path}: {message}");
        let already = self.current.contains(&line) || self.last.contains(&line);
        self.current.insert(line.clone());
        if !already {
            (self.log)(&format!("skills: {line}"));
        }
    }
}

#[derive(Debug, Clone)]
enum FolderSource {
    Local {
        directory: PathBuf,
    },
    Relayed {
        server: String,
        files: BTreeMap<String, RelayedFileMeta>,
    },
}

#[derive(Debug, Clone)]
struct RelayedFileMeta {
    uri: String,
    digest: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct CandidateFolder {
    name: String,
    label: String,
    source: FolderSource,
}

#[derive(Debug, Clone)]
struct LocalChild {
    name: String,
    is_dir: bool,
    size: u64,
    resolved_path: Option<PathBuf>,
}

fn served_children(
    skill_dir: &Path,
    target: &Path,
    label: &str,
    warnings: &mut WarningDeduper,
) -> std::io::Result<Vec<LocalChild>> {
    let mut entries: Vec<_> = fs::read_dir(target)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    let mut children = Vec::new();
    for entry in entries {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = target.join(&name);
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            children.push(LocalChild {
                name,
                is_dir: true,
                size: 0,
                resolved_path: None,
            });
            continue;
        }
        let file = if ft.is_file() {
            Some(path)
        } else if ft.is_symlink() {
            regular_file_inside(skill_dir, &path)
        } else {
            None
        };
        match file {
            None => {
                warnings.warn(
                    &format!("{label}/{name}"),
                    "is a link out of the skill folder, a link to a folder or a special file (left out)",
                );
            }
            Some(file_path) => {
                if !is_engine_file(skill_dir, &file_path) {
                    let size = fs::metadata(&file_path)?.len();
                    children.push(LocalChild {
                        name,
                        is_dir: false,
                        size,
                        resolved_path: Some(file_path),
                    });
                }
            }
        }
    }
    Ok(children)
}

fn over_limit_reason(
    skill_dir: &Path,
    label: &str,
    warnings: &mut WarningDeduper,
) -> Result<Option<String>, String> {
    let mut file_count = 0usize;
    let mut byte_count = 0u64;
    let mut pending = vec![(skill_dir.to_path_buf(), label.to_string())];
    while let Some((target, current_label)) = pending.pop() {
        let children = served_children(skill_dir, &target, &current_label, warnings)
            .map_err(|err| format!("cannot be read: {err}"))?;
        for child in children {
            if child.is_dir {
                pending.push((
                    target.join(&child.name),
                    format!("{current_label}/{}", child.name),
                ));
                continue;
            }
            file_count += 1;
            byte_count += child.size;
            if file_count > SKILL_FILE_LIMIT {
                return Ok(Some(format!("has more than {SKILL_FILE_LIMIT} files")));
            }
            if byte_count > SKILL_BYTE_LIMIT {
                return Ok(Some(format!(
                    "weighs more than {} MiB",
                    SKILL_BYTE_LIMIT / (1024 * 1024)
                )));
            }
        }
    }
    Ok(None)
}

fn find_local_skill_folders(
    agents_directory: &Path,
    warnings: &mut WarningDeduper,
) -> Vec<CandidateFolder> {
    let Ok(agents_root) = fs::canonicalize(agents_directory) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut folders = Vec::new();
    for folder in SKILL_FOLDERS {
        let base = agents_root.join(folder);
        for name in sorted_dir_names(&base) {
            if name.starts_with('.') || seen.contains(&name) {
                continue;
            }
            let label = format!("{folder}/{name}");
            let entry_path = base.join(&name);
            let Ok(directory) = fs::canonicalize(&entry_path) else {
                continue;
            };
            if !fs::metadata(&directory)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            if !is_inside(&agents_root, &directory) {
                warnings.warn(&label, "is a link out of the agents folder (skill skipped)");
                continue;
            }
            if regular_file_inside(&directory, &directory.join("SKILL.md")).is_none() {
                continue;
            }
            if !is_valid_skill_folder_name(&name) {
                warnings.warn(
                    &label,
                    "the folder name must be 1 to 64 lowercase letters, digits and single hyphens (skill skipped)",
                );
                continue;
            }
            let refusal = match over_limit_reason(&directory, &label, warnings) {
                Ok(reason) => reason,
                Err(err) => Some(err),
            };
            if let Some(reason) = refusal {
                warnings.warn(&label, &format!("{reason} (skill skipped)"));
                continue;
            }
            seen.insert(name.clone());
            folders.push(CandidateFolder {
                name,
                label,
                source: FolderSource::Local { directory },
            });
        }
    }
    folders
}

fn relayed_folder(
    server: &str,
    skill: &Value,
    warnings: &mut WarningDeduper,
) -> Option<CandidateFolder> {
    let uri = skill.get("uri").and_then(Value::as_str).unwrap_or("");
    let label = format!("{server}:{}", if uri.is_empty() { "?" } else { uri });
    if !uri.ends_with("/SKILL.md") {
        warnings.warn(&label, "is not the address of a SKILL.md (skill skipped)");
        return None;
    }
    let root = &uri[..uri.len() - "SKILL.md".len()];
    let name = root
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    if !is_valid_skill_folder_name(&name) {
        warnings.warn(
            &label,
            "its name must be 1 to 64 lowercase letters, digits and single hyphens (skill skipped)",
        );
        return None;
    }
    let Some(resources) = skill.get("resources").and_then(Value::as_array) else {
        warnings.warn(&label, "does not list its files in advance (skill skipped)");
        return None;
    };
    let mut files = BTreeMap::new();
    let mut byte_count = 0u64;
    for resource in resources {
        let res_uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
        let rel_path = res_uri.strip_prefix(root).unwrap_or("");
        let digest = resource.get("digest").and_then(Value::as_str).unwrap_or("");
        let size = resource.get("size").and_then(Value::as_u64);
        let bad_segment = rel_path.is_empty()
            || rel_path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..");
        if bad_segment || !is_valid_sha256_digest(digest) || size.is_none() {
            warnings.warn(
                &label,
                &format!(
                    "lists a file outside its folder or without a sha256 digest and size: {res_uri} (skill skipped)"
                ),
            );
            return None;
        }
        let size = size.unwrap_or(0);
        files.insert(
            rel_path.to_string(),
            RelayedFileMeta {
                uri: res_uri.to_string(),
                digest: digest.to_string(),
                size,
            },
        );
        byte_count = byte_count.saturating_add(size);
    }
    if !files.contains_key("SKILL.md") {
        warnings.warn(
            &label,
            "does not list its SKILL.md among its files (skill skipped)",
        );
        return None;
    }
    if files.len() > SKILL_FILE_LIMIT || byte_count > SKILL_BYTE_LIMIT {
        warnings.warn(
            &label,
            &format!(
                "has more than {SKILL_FILE_LIMIT} files or weighs more than {} MiB (skill skipped)",
                SKILL_BYTE_LIMIT / (1024 * 1024)
            ),
        );
        return None;
    }
    Some(CandidateFolder {
        name,
        label,
        source: FolderSource::Relayed {
            server: server.to_string(),
            files,
        },
    })
}

fn uri_of(rel_path: &str) -> String {
    let mut uri = String::from(SKILL_URI_PREFIX);
    for byte in rel_path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

fn mime_type_for_path(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "md" | "markdown" => Some("text/markdown"),
        "txt" => Some("text/plain"),
        "json" => Some("application/json"),
        "yaml" | "yml" => Some("application/yaml"),
        "toml" => Some("application/toml"),
        "xml" => Some("application/xml"),
        "html" | "htm" => Some("text/html"),
        "css" => Some("text/css"),
        "js" | "mjs" | "cjs" => Some("text/javascript"),
        "ts" | "mts" | "cts" => Some("text/typescript"),
        "py" => Some("text/x-python"),
        "rs" => Some("text/x-rust"),
        "sh" | "bash" | "zsh" => Some("application/x-sh"),
        "csv" => Some("text/csv"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "pdf" => Some("application/pdf"),
        _ => None,
    }
}

fn is_textual_mime(mime_type: Option<&str>) -> bool {
    match mime_type {
        Some(m) => {
            m.starts_with("text/")
                || matches!(
                    m,
                    "application/json"
                        | "application/xml"
                        | "application/yaml"
                        | "application/toml"
                        | "application/x-sh"
                        | "image/svg+xml"
                )
        }
        None => true,
    }
}

/// Parse `SKILL.md` frontmatter and validate required `name` / `description` and folder match.
fn parse_and_validate_frontmatter(
    bytes: &[u8],
    folder_name: &str,
) -> Result<SkillFrontmatter, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "is not valid UTF-8".to_string())?;
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().map(str::trim_end);
    if first != Some("---") {
        return Err("does not start with a --- frontmatter block".to_string());
    }
    let start = text.find('\n').map_or(text.len(), |i| i + 1);
    let mut end = start;
    let mut closed = false;
    for line in lines {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        end += line.len();
    }
    if !closed {
        return Err("frontmatter has no closing ---".to_string());
    }
    let yaml_value: Value = yaml_serde::from_str(&text[start..end])
        .map_err(|err| format!("invalid YAML frontmatter: {err}"))?;
    let Some(map) = yaml_value.as_object() else {
        return Err("frontmatter must be a mapping".to_string());
    };
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let description = map
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(name), Some(description)) = (name, description) else {
        return Err(
            "frontmatter must include non-empty \"name\" and \"description\" strings".to_string(),
        );
    };
    if name != folder_name {
        return Err(format!(
            "frontmatter \"name\" (\"{name}\") must match the last path segment (\"{folder_name}\")"
        ));
    }
    let mut extra = JsonObject::new();
    for (k, v) in map {
        if k != "name" && k != "description" {
            extra.insert(k.clone(), v.clone());
        }
    }
    let mut fm = SkillFrontmatter::new(name, description);
    fm.extra = extra;
    Ok(fm)
}

#[derive(Debug, Clone)]
struct LoadedSkillFolder {
    folder_name: String,
    skill: Skill,
    listed_resource: Resource,
    files: HashMap<String, LoadedFile>,
    directories: HashMap<String, Vec<Resource>>,
}

#[derive(Debug, Clone)]
struct LoadedFile {
    bytes: Arc<[u8]>,
    mime_type: Option<&'static str>,
}

type SkillDirEntries = BTreeMap<String, Vec<(String, bool)>>;
type CollectedSkillDir = (BTreeMap<String, PathBuf>, SkillDirEntries);

fn collect_local_files(
    skill_dir: &Path,
    folder_name: &str,
    label: &str,
    warnings: &mut WarningDeduper,
) -> Result<CollectedSkillDir, (String, String)> {
    let mut files = BTreeMap::new();
    let mut dirs: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
    let mut pending = vec![(skill_dir.to_path_buf(), String::new(), label.to_string())];
    while let Some((target, rel_dir, cur_label)) = pending.pop() {
        let children =
            served_children(skill_dir, &target, &cur_label, warnings).map_err(|err| {
                let p = if rel_dir.is_empty() {
                    folder_name.to_string()
                } else {
                    format!("{folder_name}/{rel_dir}")
                };
                (p, format!("cannot be read: {err}"))
            })?;
        let mut dir_entries = Vec::new();
        for child in children {
            let child_rel = if rel_dir.is_empty() {
                child.name.clone()
            } else {
                format!("{rel_dir}/{}", child.name)
            };
            dir_entries.push((child.name.clone(), child.is_dir));
            if child.is_dir {
                pending.push((
                    target.join(&child.name),
                    child_rel,
                    format!("{cur_label}/{}", child.name),
                ));
            } else if let Some(resolved) = child.resolved_path {
                files.insert(child_rel, resolved);
            }
        }
        dir_entries.sort_by(|a, b| a.0.cmp(&b.0));
        dirs.insert(rel_dir, dir_entries);
    }
    Ok((files, dirs))
}

fn build_directories_map(
    folder_name: &str,
    dir_entries: &BTreeMap<String, Vec<(String, bool)>>,
    file_sizes: &HashMap<String, u64>,
) -> HashMap<String, Vec<Resource>> {
    let mut out = HashMap::new();
    for (rel_dir, children) in dir_entries {
        let dir_rel = if rel_dir.is_empty() {
            folder_name.to_string()
        } else {
            format!("{folder_name}/{rel_dir}")
        };
        let dir_uri = uri_of(&dir_rel);
        let mut resources = Vec::with_capacity(children.len());
        for (name, is_dir) in children {
            let child_rel = format!("{dir_rel}/{name}");
            let child_uri = uri_of(&child_rel);
            let resource = if *is_dir {
                Resource::new(child_uri, name.clone()).with_mime_type(DIRECTORY_MIME_TYPE)
            } else {
                let mut res = Resource::new(child_uri.clone(), name.clone());
                if let Some(mt) = mime_type_for_path(name) {
                    res = res.with_mime_type(mt);
                }
                if let Some(&sz) = file_sizes.get(&child_uri) {
                    res = res.with_size(sz);
                }
                res
            };
            resources.push(resource);
        }
        out.insert(dir_uri, resources);
    }
    out
}

fn load_local_skill(
    folder: &CandidateFolder,
    directory: &Path,
    warnings: &mut WarningDeduper,
) -> Option<LoadedSkillFolder> {
    let (file_paths, dir_entries) =
        match collect_local_files(directory, &folder.name, &folder.label, warnings) {
            Ok(v) => v,
            Err((rel_path, err)) => {
                warnings.warn(&folder.label, &format!("{rel_path} {err} (skill skipped)"));
                return None;
            }
        };
    let mut loaded_files = HashMap::new();
    let mut skill_resources = Vec::new();
    let mut file_sizes = HashMap::new();
    let mut total_bytes = 0u64;
    let mut skill_md_bytes: Option<Vec<u8>> = None;

    for (rel_path, abs_path) in &file_paths {
        let meta = match fs::metadata(abs_path) {
            Ok(m) => m,
            Err(err) => {
                warnings.warn(
                    &folder.label,
                    &format!(
                        "{}/{rel_path} cannot be read: {err} (skill skipped)",
                        folder.name
                    ),
                );
                return None;
            }
        };
        if meta.len() > SKILL_BYTE_LIMIT
            || total_bytes.saturating_add(meta.len()) > SKILL_BYTE_LIMIT
        {
            warnings.warn(
                &folder.label,
                &format!(
                    "weighs more than {} MiB (skill skipped)",
                    SKILL_BYTE_LIMIT / (1024 * 1024)
                ),
            );
            return None;
        }
        let bytes = match fs::read(abs_path) {
            Ok(b) => b,
            Err(err) => {
                warnings.warn(
                    &folder.label,
                    &format!(
                        "{}/{rel_path} cannot be read: {err} (skill skipped)",
                        folder.name
                    ),
                );
                return None;
            }
        };
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        if total_bytes > SKILL_BYTE_LIMIT {
            warnings.warn(
                &folder.label,
                &format!(
                    "weighs more than {} MiB (skill skipped)",
                    SKILL_BYTE_LIMIT / (1024 * 1024)
                ),
            );
            return None;
        }
        if rel_path == "SKILL.md" {
            skill_md_bytes = Some(bytes.clone());
        }
        let full_rel = format!("{}/{rel_path}", folder.name);
        let uri = uri_of(&full_rel);
        let size = bytes.len() as u64;
        skill_resources.push(SkillResource::from_bytes(uri.clone(), &bytes));
        file_sizes.insert(uri.clone(), size);
        loaded_files.insert(
            uri,
            LoadedFile {
                bytes: Arc::from(bytes),
                mime_type: mime_type_for_path(rel_path),
            },
        );
    }

    let manifest_bytes = skill_md_bytes?;
    let frontmatter = match parse_and_validate_frontmatter(&manifest_bytes, &folder.name) {
        Ok(fm) => fm,
        Err(reason) => {
            warnings.warn(
                &format!("{}/SKILL.md", folder.name),
                &format!("{reason} (skill skipped)"),
            );
            return None;
        }
    };
    skill_resources.sort_by(|a, b| a.uri.cmp(&b.uri));
    let uri = uri_of(&format!("{}/SKILL.md", folder.name));
    let listed_resource = Resource::new(uri.clone(), frontmatter.name.clone())
        .with_description(frontmatter.description.clone())
        .with_mime_type("text/markdown")
        .with_size(manifest_bytes.len() as u64);
    let skill = Skill::new(uri, frontmatter, SkillResources::Files(skill_resources));
    if let Err(err) = skill.validate() {
        warnings.warn(
            &format!("{}/SKILL.md", folder.name),
            &format!("{err} (skill skipped)"),
        );
        return None;
    }
    let directories = build_directories_map(&folder.name, &dir_entries, &file_sizes);
    Some(LoadedSkillFolder {
        folder_name: folder.name.clone(),
        skill,
        listed_resource,
        files: loaded_files,
        directories,
    })
}

async fn load_relayed_skill(
    folder: &CandidateFolder,
    server: &str,
    relayed_files: &BTreeMap<String, RelayedFileMeta>,
    relay: &dyn ServerSkillsRelay,
    warnings: &mut WarningDeduper,
) -> Option<LoadedSkillFolder> {
    let mut loaded_files = HashMap::new();
    let mut skill_resources = Vec::new();
    let mut file_sizes = HashMap::new();
    let mut dir_children: BTreeMap<String, HashSet<(String, bool)>> = BTreeMap::new();
    let mut skill_md_bytes: Option<Vec<u8>> = None;

    for (rel_path, meta) in relayed_files {
        let read_res = match relay.read_file(server.to_string(), meta.uri.clone()).await {
            Ok(v) => v,
            Err(err) => {
                warnings.warn(
                    &folder.label,
                    &format!(
                        "{}/{rel_path} cannot be read: {err} (skill skipped)",
                        folder.name
                    ),
                );
                return None;
            }
        };
        let contents = read_res
            .get("contents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let content = contents
            .iter()
            .find(|item| item.get("uri").and_then(Value::as_str) == Some(meta.uri.as_str()))
            .or_else(|| contents.first());
        let bytes = match content {
            Some(c) if c.get("blob").and_then(Value::as_str).is_some() => {
                let b64 = c.get("blob").and_then(Value::as_str).unwrap_or("");
                match base64_decode(b64) {
                    Ok(b) => b,
                    Err(err) => {
                        warnings.warn(
                            &folder.label,
                            &format!(
                                "{}/{rel_path} invalid base64: {err} (skill skipped)",
                                folder.name
                            ),
                        );
                        return None;
                    }
                }
            }
            Some(c) if c.get("text").and_then(Value::as_str).is_some() => c
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .as_bytes()
                .to_vec(),
            _ => {
                warnings.warn(
                    &folder.label,
                    &format!(
                        "{}/{rel_path}: its server returned no content (skill skipped)",
                        folder.name
                    ),
                );
                return None;
            }
        };
        let digest = sha256_digest(&bytes);
        if bytes.len() as u64 != meta.size || digest != meta.digest {
            warnings.warn(
                &folder.label,
                &format!(
                    "{}/{rel_path} does not match the digest and size its server announced (skill skipped)",
                    folder.name
                ),
            );
            return None;
        }
        if rel_path == "SKILL.md" {
            skill_md_bytes = Some(bytes.clone());
        }

        // Populate directory tree entries for resources/directory/read.
        let parts: Vec<&str> = rel_path.split('/').collect();
        let mut parent = String::new();
        for (idx, part) in parts.iter().enumerate() {
            let is_dir = idx + 1 < parts.len();
            dir_children
                .entry(parent.clone())
                .or_default()
                .insert(((*part).to_string(), is_dir));
            if is_dir {
                parent = if parent.is_empty() {
                    (*part).to_string()
                } else {
                    format!("{parent}/{part}")
                };
            }
        }

        let full_rel = format!("{}/{rel_path}", folder.name);
        let uri = uri_of(&full_rel);
        let size = bytes.len() as u64;
        skill_resources.push(SkillResource::new(uri.clone(), digest, size));
        file_sizes.insert(uri.clone(), size);
        loaded_files.insert(
            uri,
            LoadedFile {
                bytes: Arc::from(bytes),
                mime_type: mime_type_for_path(rel_path),
            },
        );
    }

    let manifest_bytes = skill_md_bytes?;
    let frontmatter = match parse_and_validate_frontmatter(&manifest_bytes, &folder.name) {
        Ok(fm) => fm,
        Err(reason) => {
            warnings.warn(
                &format!("{}/SKILL.md", folder.name),
                &format!("{reason} (skill skipped)"),
            );
            return None;
        }
    };
    skill_resources.sort_by(|a, b| a.uri.cmp(&b.uri));
    let uri = uri_of(&format!("{}/SKILL.md", folder.name));
    let listed_resource = Resource::new(uri.clone(), frontmatter.name.clone())
        .with_description(frontmatter.description.clone())
        .with_mime_type("text/markdown")
        .with_size(manifest_bytes.len() as u64);
    let skill = Skill::new(uri, frontmatter, SkillResources::Files(skill_resources));
    if let Err(err) = skill.validate() {
        warnings.warn(
            &format!("{}/SKILL.md", folder.name),
            &format!("{err} (skill skipped)"),
        );
        return None;
    }
    let dir_entries: BTreeMap<String, Vec<(String, bool)>> = dir_children
        .into_iter()
        .map(|(k, set)| {
            let mut v: Vec<_> = set.into_iter().collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            (k, v)
        })
        .collect();
    let directories = build_directories_map(&folder.name, &dir_entries, &file_sizes);
    Some(LoadedSkillFolder {
        folder_name: folder.name.clone(),
        skill,
        listed_resource,
        files: loaded_files,
        directories,
    })
}

#[derive(Debug, Default)]
struct SkillsSnapshot {
    skills: Vec<Skill>,
    listed: Vec<Resource>,
    files: HashMap<String, LoadedFile>,
    directories: HashMap<String, Vec<Resource>>,
}

impl SkillsSnapshot {
    fn from_loaded(loaded: Vec<LoadedSkillFolder>) -> Self {
        let mut skills = Vec::with_capacity(loaded.len());
        let mut listed = Vec::with_capacity(loaded.len());
        let mut files = HashMap::new();
        let mut directories = HashMap::new();
        for item in loaded {
            skills.push(item.skill);
            listed.push(item.listed_resource);
            files.extend(item.files);
            directories.extend(item.directories);
        }
        skills.sort_by(|a, b| a.uri.cmp(&b.uri));
        listed.sort_by(|a, b| a.uri.cmp(&b.uri));
        Self {
            skills,
            listed,
            files,
            directories,
        }
    }
}

fn folder_fingerprint(agents_directory: &Path) -> String {
    let mut lines = Vec::new();
    let mut pending: Vec<PathBuf> = SKILL_FOLDERS
        .iter()
        .map(|f| agents_directory.join(f))
        .collect();
    while let Some(directory) = pending.pop() {
        if lines.len() >= FINGERPRINT_ENTRY_LIMIT {
            break;
        }
        for name in sorted_dir_names(&directory) {
            if name.starts_with('.') {
                continue;
            }
            if lines.len() >= FINGERPRINT_ENTRY_LIMIT {
                break;
            }
            let path = directory.join(&name);
            let meta = fs::symlink_metadata(&path);
            match meta {
                Ok(m) if m.is_dir() => {
                    lines.push(path.to_string_lossy().into_owned());
                    pending.push(path);
                }
                Ok(m) => {
                    let mtime_ms = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    lines.push(format!("{}:{}:{mtime_ms}", path.display(), m.len()));
                }
                Err(_) => {
                    lines.push(format!("{}:?:?", path.display()));
                }
            }
        }
    }
    lines.join("\n")
}

/// Live SEP-2640 skills catalog backed by the agents directory and optional daemon relay.
pub struct AgentSkillsCatalog {
    agents_directory: PathBuf,
    include_agents: bool,
    relay: Option<Arc<dyn ServerSkillsRelay>>,
    snapshot: RwLock<Arc<SkillsSnapshot>>,
    warnings: Mutex<WarningDeduper>,
    refresh_lock: tokio::sync::Mutex<()>,
    first_read_rx: watch::Receiver<bool>,
    first_read_tx: watch::Sender<bool>,
    on_changed: Mutex<Option<OnChangedFn>>,
    watcher_started: AtomicBool,
    _watcher: Mutex<Option<RecommendedWatcher>>,
}

impl AgentSkillsCatalog {
    /// Create an initially empty catalog and immediately spawn its background initial load
    /// (plus filesystem watcher / poller when `include_agents` is true).
    pub fn start(
        agents_directory: PathBuf,
        include_agents: bool,
        relay: Option<Arc<dyn ServerSkillsRelay>>,
        log: LogFn,
    ) -> Arc<Self> {
        let (first_read_tx, first_read_rx) = watch::channel(false);
        let catalog = Arc::new(Self {
            agents_directory,
            include_agents,
            relay,
            snapshot: RwLock::new(Arc::new(SkillsSnapshot::default())),
            warnings: Mutex::new(WarningDeduper::new(log)),
            refresh_lock: tokio::sync::Mutex::new(()),
            first_read_rx,
            first_read_tx,
            on_changed: Mutex::new(None),
            watcher_started: AtomicBool::new(false),
            _watcher: Mutex::new(None),
        });
        let bg = Arc::clone(&catalog);
        tokio::spawn(async move {
            bg.refresh().await;
            let _ = bg.first_read_tx.send(true);
            if bg.include_agents {
                bg.start_watching();
            }
        });
        catalog
    }

    /// Register a callback invoked whenever the published skill list changes (including after
    /// the initial background load populates the catalog).
    pub fn set_on_changed(&self, callback: OnChangedFn) {
        let mut guard = self.on_changed.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(callback);
    }

    /// Wait for the initial catalog load up to `timeout` (matches `holdCatalogRequests`).
    pub async fn wait_first_read(&self, timeout: Duration) {
        if *self.first_read_rx.borrow() {
            return;
        }
        let mut rx = self.first_read_rx.clone();
        let _ = tokio::time::timeout(timeout, async move {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }

    /// Re-scan the agents directory and optional server relay, atomically swapping the snapshot.
    pub async fn refresh(&self) {
        let _guard = self.refresh_lock.lock().await;
        {
            let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
            w.begin_cycle();
        }

        let agents_dir = self.agents_directory.clone();
        let include_agents = self.include_agents;
        let (own_folders, own_warnings) = if include_agents {
            tokio::task::spawn_blocking(move || {
                let collector: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
                let collector_cb = Arc::clone(&collector);
                let mut w = WarningDeduper::new(Arc::new(move |msg| {
                    let stripped = msg.strip_prefix("skills: ").unwrap_or(msg);
                    if let Some((p, m)) = stripped.split_once(": ") {
                        collector_cb
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((p.to_string(), m.to_string()));
                    }
                }));
                let found = find_local_skill_folders(&agents_dir, &mut w);
                let collected =
                    std::mem::take(&mut *collector.lock().unwrap_or_else(|e| e.into_inner()));
                (found, collected)
            })
            .await
            .unwrap_or_default()
        } else {
            (Vec::new(), Vec::new())
        };
        if !own_warnings.is_empty() {
            let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
            for (p, m) in own_warnings {
                w.warn(&p, &m);
            }
        }

        let mut taken: HashSet<String> = own_folders.iter().map(|f| f.name.clone()).collect();
        let relayed = if let Some(relay) = &self.relay {
            let listing = relay.list().await;
            let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
            match listing {
                Ok(listing) => {
                    for err in &listing.errors {
                        w.warn(&err.server, &format!("skills not served: {}", err.error));
                    }
                    let mut out = Vec::new();
                    for entry in &listing.servers {
                        for skill in &entry.skills {
                            let Some(folder) = relayed_folder(&entry.server, skill, &mut w) else {
                                continue;
                            };
                            if taken.contains(&folder.name) {
                                w.warn(
                                    &folder.label,
                                    &format!(
                                        "a skill named {} is already served (skill skipped)",
                                        folder.name
                                    ),
                                );
                                continue;
                            }
                            taken.insert(folder.name.clone());
                            out.push(folder);
                        }
                    }
                    out
                }
                Err(err) => {
                    w.warn("servers", &format!("their skills are not served: {err}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        let mut candidates = own_folders;
        candidates.extend(relayed);

        let mut loaded = Vec::new();
        let mut left_out = Vec::new();
        for folder in &candidates {
            let loaded_one = match &folder.source {
                FolderSource::Local { directory } => {
                    let folder_clone = folder.clone();
                    let dir_clone = directory.clone();
                    let (res, local_warnings) = tokio::task::spawn_blocking(move || {
                        let collector: Arc<Mutex<Vec<(String, String)>>> =
                            Arc::new(Mutex::new(Vec::new()));
                        let collector_cb = Arc::clone(&collector);
                        let mut w = WarningDeduper::new(Arc::new(move |msg| {
                            let stripped = msg.strip_prefix("skills: ").unwrap_or(msg);
                            if let Some((p, m)) = stripped.split_once(": ") {
                                collector_cb
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push((p.to_string(), m.to_string()));
                            }
                        }));
                        let res = load_local_skill(&folder_clone, &dir_clone, &mut w);
                        let collected = std::mem::take(
                            &mut *collector.lock().unwrap_or_else(|e| e.into_inner()),
                        );
                        (res, collected)
                    })
                    .await
                    .unwrap_or((None, Vec::new()));
                    if !local_warnings.is_empty() {
                        let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
                        for (p, m) in local_warnings {
                            w.warn(&p, &m);
                        }
                    }
                    res
                }
                FolderSource::Relayed { server, files } => {
                    if let Some(relay) = &self.relay {
                        // Load relayed files without holding the mutex across awaits.
                        let mut temp_warnings = Vec::new();
                        let res = load_relayed_skill_deferred(
                            folder,
                            server,
                            files,
                            relay.as_ref(),
                            &mut temp_warnings,
                        )
                        .await;
                        let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
                        for (p, m) in temp_warnings {
                            w.warn(&p, &m);
                        }
                        res
                    } else {
                        None
                    }
                }
            };
            let Some(item) = loaded_one else {
                continue;
            };
            if loaded.len() < SERVED_SKILL_LIMIT {
                loaded.push(item);
            } else {
                left_out.push(item.folder_name);
            }
        }

        if !left_out.is_empty() {
            let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
            w.warn(
                "limit",
                &format!(
                    "only {} skills are served, the most a client lists for one server being {SERVED_SKILL_LIMIT} (yours first, then third-party ones, each in alphabetical order, then those servers ship); left out: {}",
                    loaded.len(),
                    left_out.join(", ")
                ),
            );
        }

        {
            let mut w = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
            w.finish_cycle();
        }

        let new_snapshot = Arc::new(SkillsSnapshot::from_loaded(loaded));
        let changed = {
            let mut current = self.snapshot.write().unwrap_or_else(|e| e.into_inner());
            let changed = current.skills != new_snapshot.skills;
            *current = new_snapshot;
            changed
        };

        if changed {
            let cb = self
                .on_changed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = cb {
                cb();
            }
        }
    }

    fn start_watching(self: &Arc<Self>) {
        if self.watcher_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let raw_agents_dir = self.agents_directory.clone();
        let canonical_agents_dir = fs::canonicalize(&self.agents_directory)
            .unwrap_or_else(|_| self.agents_directory.clone());
        let watch_target = canonical_agents_dir.clone();
        let tx_watch = tx.clone();

        // Try native recursive watcher; if the directory does not exist yet or watch fails,
        // fall back to fingerprint polling.
        let watch_ok =
            match notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
                if let Ok(event) = res {
                    let relevant = event.paths.is_empty()
                        || event.paths.iter().any(|p| {
                            let rel = p
                                .strip_prefix(&canonical_agents_dir)
                                .or_else(|_| p.strip_prefix(&raw_agents_dir))
                                .unwrap_or(p);
                            let mut comps = rel.components();
                            let Some(first_comp) = comps.next() else {
                                // Event on the watched agents directory itself.
                                return true;
                            };
                            let first = first_comp.as_os_str().to_str().unwrap_or("");
                            SKILL_FOLDERS.contains(&first)
                                && !rel.components().any(|c| {
                                    c.as_os_str().to_str().is_some_and(|s| s.starts_with('.'))
                                })
                        });
                    if relevant {
                        let _ = tx_watch.send(());
                    }
                }
            }) {
                Ok(mut watcher) => {
                    if watcher
                        .watch(&watch_target, RecursiveMode::Recursive)
                        .is_ok()
                    {
                        let mut guard = self._watcher.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = Some(watcher);
                        true
                    } else {
                        false
                    }
                }
                Err(_) => false,
            };

        // Debounced reload loop.
        let catalog_reload = Arc::clone(self);
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                tokio::time::sleep(Duration::from_millis(RELOAD_DEBOUNCE_MS)).await;
                while rx.try_recv().is_ok() {}
                catalog_reload.refresh().await;
            }
        });

        // Poll when native recursive watch isn't available or the directory didn't exist yet.
        let has_native_recursive_watch = cfg!(any(target_os = "macos", target_os = "windows"));
        if !watch_ok || !has_native_recursive_watch {
            let catalog_poll = Arc::clone(self);
            let tx_poll = tx;
            tokio::spawn(async move {
                let dir_init = catalog_poll.agents_directory.clone();
                let mut last = tokio::task::spawn_blocking(move || folder_fingerprint(&dir_init))
                    .await
                    .unwrap_or_default();
                let mut interval = tokio::time::interval(Duration::from_millis(POLL_INTERVAL_MS));
                interval.tick().await;
                loop {
                    interval.tick().await;
                    let dir_cur = catalog_poll.agents_directory.clone();
                    let current = tokio::task::spawn_blocking(move || folder_fingerprint(&dir_cur))
                        .await
                        .unwrap_or_default();
                    if current != last {
                        last = current;
                        let _ = tx_poll.send(());
                    }
                }
            });
        }
    }

    fn current(&self) -> Arc<SkillsSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn list_skills(&self) -> ListSkillsResult {
        ListSkillsResult::with_all_items(self.current().skills.clone())
    }

    pub fn get_skill(&self, uri: &str) -> Result<GetSkillResult, ErrorData> {
        self.current()
            .skills
            .iter()
            .find(|s| s.uri == uri)
            .map(|s| GetSkillResult::new(s.clone()))
            .ok_or_else(|| ErrorData::invalid_params(format!("unknown skill {uri}"), None))
    }

    pub fn list_resources(&self) -> ListResourcesResult {
        ListResourcesResult::with_all_items(self.current().listed.clone())
    }

    pub fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, ErrorData> {
        let snapshot = self.current();
        let Some(file) = snapshot.files.get(uri) else {
            return Err(ErrorData::invalid_params(
                format!("unknown resource {uri}"),
                None,
            ));
        };
        let text = is_textual_mime(file.mime_type)
            .then_some(file.bytes.as_ref())
            .filter(|b| !b.contains(&0))
            .and_then(|b| std::str::from_utf8(b).ok());
        let contents = match text {
            Some(t) => ResourceContents::text(t, uri),
            None => ResourceContents::blob(base64_encode(&file.bytes), uri),
        };
        let contents = match file.mime_type {
            Some(mt) => contents.with_mime_type(mt),
            None => contents,
        };
        Ok(ReadResourceResult::new(vec![contents]))
    }

    pub fn read_resource_directory(
        &self,
        uri: &str,
    ) -> Result<ReadResourceDirectoryResult, ErrorData> {
        let normalized = uri.trim_end_matches('/');
        self.current()
            .directories
            .get(normalized)
            .map(|children| ReadResourceDirectoryResult::with_all_items(children.clone()))
            .ok_or_else(|| ErrorData::invalid_params(format!("not a directory: {uri}"), None))
    }
}

async fn load_relayed_skill_deferred(
    folder: &CandidateFolder,
    server: &str,
    relayed_files: &BTreeMap<String, RelayedFileMeta>,
    relay: &dyn ServerSkillsRelay,
    out_warnings: &mut Vec<(String, String)>,
) -> Option<LoadedSkillFolder> {
    let collector: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let collector_clone = Arc::clone(&collector);
    let mut dummy = WarningDeduper::new(Arc::new(move |msg| {
        let stripped = msg.strip_prefix("skills: ").unwrap_or(msg);
        if let Some((p, m)) = stripped.split_once(": ") {
            collector_clone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((p.to_string(), m.to_string()));
        }
    }));
    let res = load_relayed_skill(folder, server, relayed_files, relay, &mut dummy).await;
    out_warnings.extend(
        collector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..),
    );
    res
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length");
    }
    let val = |b: u8| -> Result<u8, &'static str> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 character"),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return Err("invalid base64 padding");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mcphub-skills-rs-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(agents: &Path, folder: &str, name: &str, files: &[(&str, &str)]) {
        let dir = agents.join(folder).join(name);
        for (rel, content) in files {
            let target = dir.join(rel);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, content).unwrap();
        }
    }

    #[tokio::test]
    async fn local_skills_precedence_validation_and_notices_match_js() {
        let root = temp_dir("basic");
        let agents = root.join("agents");
        let git_md = "---\nname: git-workflow\ndescription: Follow the team Git workflow.\n---\n# git-workflow\n";
        let review_md = "# Review\n\nTwo approvals.\n";
        let pdf_md = "---\nname: pdf-tools\ndescription: \"Work with PDF files.\"\nlicense: MIT\nmetadata:\n  author: someone\n---\n# pdf\n";
        write_skill(
            &agents,
            "skills",
            "git-workflow",
            &[
                ("SKILL.md", git_md),
                ("references/REVIEW.md", review_md),
                (".DS_Store", "hidden"),
            ],
        );
        write_skill(
            &agents,
            "vendor",
            "git-workflow",
            &[(
                "SKILL.md",
                "---\nname: git-workflow\ndescription: Shadowed.\n---\n",
            )],
        );
        write_skill(
            &agents,
            "vendor",
            "pdf-tools",
            &[
                ("SKILL.md", pdf_md),
                ("skill.source.json", "{\"repo\":\"secret\"}"),
            ],
        );
        write_skill(
            &agents,
            "skills",
            "Bad_Name",
            &[("SKILL.md", "---\nname: Bad_Name\ndescription: x\n---\n")],
        );
        write_skill(
            &agents,
            "skills",
            "mismatch",
            &[("SKILL.md", "---\nname: other\ndescription: x\n---\n")],
        );

        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let logs_cb = Arc::clone(&logs);
        let catalog = AgentSkillsCatalog::start(
            agents.clone(),
            true,
            None,
            Arc::new(move |line| {
                logs_cb.lock().unwrap().push(line.to_string());
            }),
        );
        catalog.wait_first_read(Duration::from_secs(5)).await;

        let listed = catalog.list_skills();
        let names: Vec<&str> = listed.skills.iter().map(|s| s.name()).collect();
        assert_eq!(names, vec!["git-workflow", "pdf-tools"]);

        let pdf = catalog.get_skill("skill://pdf-tools/SKILL.md").unwrap();
        assert_eq!(
            pdf.skill.frontmatter.extra.get("license"),
            Some(&Value::String("MIT".into()))
        );
        assert!(catalog
            .read_resource("skill://pdf-tools/skill.source.json")
            .is_err());

        let dir = catalog
            .read_resource_directory("skill://git-workflow")
            .unwrap();
        let dir_names: Vec<&str> = dir.resources.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(dir_names, vec!["SKILL.md", "references"]);

        // Skills notice for non-wired app vs wired app.
        fs::write(
            agents.join(".manifest.json"),
            r#"{"tools":["claude","cursor"]}"#,
        )
        .unwrap();
        assert!(skills_notice(&agents, Some("claude-code")).is_none());
        assert!(skills_notice(&agents, Some("cursor")).is_none());
        assert!(skills_notice(&agents, Some("claude-ai")).is_some());

        let logged = logs.lock().unwrap().join("\n");
        assert!(logged.contains("skills/Bad_Name: the folder name must be"));
        assert!(logged.contains("mismatch/SKILL.md:"));

        let _ = fs::remove_dir_all(&root);
    }

    // Ported from client/test-offline.js: the notice and the mcphub_call note, on the agents
    // folder that suite builds (3 skills once the shadowed one is counted once).
    #[test]
    fn skills_notice_and_tool_note_match_client_test_offline_js() {
        const NOTICE: &str = "The user has 3 agent skills (playbooks) this app does not load by itself. List them: mcphub_call server \"mcphub\", tool \"skills_list\". Before a task one of them covers, read it: tool \"skill_read\", arguments {\"name\":\"<skill>\"}.";
        const CALL_DESCRIPTION: &str = "Call one child MCP tool directly with project-level resource and server guards. Unknown tool or server names return the closest matching tools; wrong arguments return the tool's signature. For a list result, pass fields and max_rows to keep it small.";

        let root = temp_dir("notice");
        let agents = root.join("agents");
        let no_agents = root.join("no-agents");
        for skill in [
            "skills/deploy",
            "vendor/deploy",
            "vendor/audit",
            "plugins/kit/skills/polish",
        ] {
            let dir = agents.join(skill);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), "---\nname: x\ndescription: y\n---\n").unwrap();
        }
        fs::create_dir_all(agents.join("skills").join("draft")).unwrap();
        fs::write(agents.join(".manifest.json"), r#"{"tools":["claude"]}"#).unwrap();

        // Only a connected tool is left out.
        assert_eq!(
            skills_notice(&agents, Some("claude-ai")).as_deref(),
            Some(NOTICE)
        );
        assert_eq!(
            skills_notice(&agents, Some("cursor-vscode")).as_deref(),
            Some(NOTICE)
        );
        assert_eq!(skills_notice(&agents, Some("claude-code")), None);
        fs::write(
            agents.join(".manifest.json"),
            r#"{"tools":["claude","cursor"]}"#,
        )
        .unwrap();
        assert_eq!(skills_notice(&agents, Some("cursor-vscode")), None);
        assert_eq!(
            skills_notice(&agents, Some("claude-ai")).as_deref(),
            Some(NOTICE)
        );
        assert_eq!(skills_notice(&no_agents, Some("claude-ai")), None);

        assert_eq!(
            SKILLS_TOOL_NOTE,
            " Also serves the user's agent skills (playbooks, how-tos) this app does not load: server \"mcphub\", tool \"skills_list\" lists them, tool \"skill_read\" with arguments {\"name\":\"<skill>\"} reads one before a task it covers."
        );
        let schema = Arc::new(serde_json::Map::new());
        let plain_tools = vec![
            Tool::new("mcphub_search", "Find.", Arc::clone(&schema)),
            Tool::new("mcphub_call", CALL_DESCRIPTION, Arc::clone(&schema)),
            Tool::new("mcphub_run", "Run.", Arc::clone(&schema)),
        ];
        let mut listed_tools = plain_tools.clone();
        listed_tools[1].description = Some(format!("{CALL_DESCRIPTION}{SKILLS_TOOL_NOTE}").into());
        for app in [Some("claude-ai"), Some("some-new-app"), Some(""), None] {
            let mut tools = plain_tools.clone();
            announce_skills_in_tools(&mut tools, &agents, app);
            assert_eq!(tools, listed_tools, "{app:?}");
        }
        for app in ["claude-code", "cursor", "cursor-vscode"] {
            let mut tools = plain_tools.clone();
            announce_skills_in_tools(&mut tools, &agents, Some(app));
            assert_eq!(tools, plain_tools, "{app}");
        }
        let mut tools = plain_tools.clone();
        announce_skills_in_tools(&mut tools, &no_agents, Some("claude-ai"));
        assert_eq!(tools, plain_tools);

        // One skill: the singular.
        let single = root.join("single");
        fs::create_dir_all(single.join("skills").join("deploy")).unwrap();
        fs::write(
            single.join("skills").join("deploy").join("SKILL.md"),
            "---\nname: deploy\ndescription: Ship it.\n---\n",
        )
        .unwrap();
        assert!(skills_notice(&single, Some("claude-ai"))
            .unwrap()
            .starts_with("The user has 1 agent skill (playbooks) this app"));

        let _ = fs::remove_dir_all(&root);
    }
}
