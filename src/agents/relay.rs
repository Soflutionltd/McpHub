//! Central policy for plugin skills and native lifecycle callbacks.
//! Client and workspace are routing hints only. They never grant MCP permissions.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ALL: &str = "*";
const PROTECTED: &str = "garde-fous";

pub fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        && !matches!(s, "__proto__" | "prototype" | "constructor")
}

pub fn validate(policy: &Value) -> Result<(), String> {
    let bad = "Invalid plugin scope";
    let plugins = policy.as_object().ok_or(bad)?;
    if plugins.len() > 1024 {
        return Err(bad.into());
    }
    for (plugin, projects) in plugins {
        if !valid_id(plugin) || plugin.eq_ignore_ascii_case(PROTECTED) {
            return Err("Invalid or protected plugin".into());
        }
        for (root, agents) in projects.as_object().ok_or(bad)? {
            if root != ALL
                && (!Path::new(root).is_absolute()
                    || root.len() > 4096
                    || root.contains('\0')
                    || Path::new(root)
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)))
            {
                return Err(bad.into());
            }
            for (agent, flag) in agents.as_object().ok_or(bad)? {
                if (agent != ALL && !valid_id(agent)) || !flag.is_boolean() {
                    return Err(bad.into());
                }
            }
        }
    }
    Ok(())
}

pub struct Scope {
    policy: Value,
    agent: String,
    folder: Option<PathBuf>,
}

impl Scope {
    pub fn current(client: &str, folder: Option<&Path>) -> Result<Self, String> {
        let path = crate::instance::hub_dir().join("config.json");
        let doc: Value = match std::fs::read(path) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|_| "Invalid hub configuration")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(_) => return Err("Cannot read plugin policy".into()),
        };
        let policy = doc
            .pointer("/settings/pluginSwitches")
            .cloned()
            .unwrap_or_else(|| json!({}));
        validate(&policy)?;
        Ok(Self::new(policy, client, folder))
    }

    fn new(policy: Value, client: &str, folder: Option<&Path>) -> Self {
        let agent = super::coverage::tool_of_client(client)
            .unwrap_or(client)
            .to_ascii_lowercase();
        let agent = match agent.as_str() {
            "claude desktop" | "claude-desktop" => "claude-ai".to_owned(),
            _ => agent,
        };
        let folder = folder
            .filter(|p| p.is_absolute())
            .and_then(|p| p.canonicalize().ok());
        Self {
            policy,
            agent,
            folder,
        }
    }

    pub fn allows(&self, plugin: &str) -> bool {
        if plugin.eq_ignore_ascii_case(PROTECTED) {
            return true;
        }
        let Some(scopes) = self.policy.get(plugin) else {
            return true;
        };
        let resolve = |row: &Value| {
            row.get(&self.agent)
                .or_else(|| row.get(ALL))
                .and_then(Value::as_bool)
        };
        // Longest matching directory, then application, then the global switch.
        self.folder
            .iter()
            .flat_map(|p| p.ancestors())
            .filter_map(Path::to_str)
            .find_map(|path| resolve(&scopes[path]))
            .or_else(|| resolve(&scopes[ALL]))
            .unwrap_or(true)
    }

    pub fn visible(&self, origin: &str) -> bool {
        origin
            .strip_prefix("plugin:")
            .is_none_or(|id| self.allows(id))
    }
}

#[test]
fn desktop_aliases_share_an_override_independent_of_claude_code() {
    let rules = json!({"kit":{"*":{"claude-ai":false,"claude":true}}});
    for app in ["claude-ai", "Claude Desktop", "claude-desktop"] {
        assert!(!Scope::new(rules.clone(), app, None).allows("kit"));
    }
    assert!(Scope::new(rules, "claude-code", None).allows("kit"));
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn hooks_path(root: &Path) -> PathBuf {
    root.join("hooks/hooks.json")
}

pub(super) fn portable(dir: &Path) -> bool {
    dir.join("cursor/skills").is_dir()
        || dir.join("cursor/agents").is_dir()
        || dir.join("skills").is_dir()
        || hooks_path(dir).is_file()
        || dir.join("agents").is_dir()
        || hooks_path(&dir.join("cursor")).is_file()
}

// Keep event names, matchers, timeouts and environment in the adapter. Commands
// stay in the managed original; never take a command or shell from an MCP request.
pub(super) fn prepare(copy: &Path, folder: &str, exe: &Path) -> Result<(), String> {
    if !valid_id(folder) {
        return Err("Invalid plugin folder".into());
    }
    let cursor = copy.join(".cursor-plugin/plugin.json").is_file() && copy.ends_with("cursor");
    let path = hooks_path(copy);
    if path.exists() {
        let raw = std::fs::read(&path).map_err(|e| e.to_string())?;
        let mut doc: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let hash = digest(&raw);
        let bin = exe.to_str().ok_or("Unsupported executable path")?;
        if !exe.is_absolute() || bin.contains(['"', '$', '`', '\n', '\r', '%', '!']) {
            return Err("Unsafe relay path".into());
        }
        for (event, groups) in doc["hooks"].as_object_mut().ok_or("Invalid hooks")? {
            if !valid_id(event) {
                return Err("Invalid hook event".into());
            }
            for (i, group) in groups
                .as_array_mut()
                .ok_or("Invalid hook groups")?
                .iter_mut()
                .enumerate()
            {
                if cursor {
                    if !group["command"].is_string() {
                        return Err("Unsupported Cursor callback".into());
                    }
                    group["command"] = json!(format!(
                        r#""{bin}" agents plugin-hook {folder} cursor.{event} {i} 0 {hash}"#
                    ));
                    continue;
                }
                for (j, hook) in group["hooks"]
                    .as_array_mut()
                    .ok_or("Invalid hook list")?
                    .iter_mut()
                    .enumerate()
                {
                    if hook["type"] != "command" || !hook["command"].is_string() {
                        return Err(
                            "Unsupported native plugin hook; previous installation retained".into(),
                        );
                    }
                    let command =
                        format!(r#""{bin}" agents plugin-hook {folder} {event} {i} {j} {hash}"#);
                    for key in ["command", "windows", "commandWindows"] {
                        if hook.get(key).is_some() {
                            hook[key] = json!(command);
                        }
                    }
                }
            }
        }
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    }
    // Keep native discovery (slash commands and agents), but deliver only a
    // pointer. Switching policy never requires rebuilding these tiny adapters.
    for area in ["skills", "agents"] {
        let dir = copy.join(area);
        if !dir.is_dir() {
            continue;
        }
        let files = super::plugins::files(&dir, &[]);
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        for file in files {
            let (id, kind) = match area {
                "skills" if file.components().count() == 2 && file.ends_with("SKILL.md") => {
                    (file.parent().and_then(Path::file_name), "")
                }
                "agents"
                    if file.components().count() == 1
                        && file.extension().is_some_and(|s| s == "md") =>
                {
                    (file.file_stem(), "agent:")
                }
                _ => continue,
            };
            let name = id
                .and_then(|s| s.to_str())
                .filter(|s| valid_id(s))
                .ok_or("Unsupported plugin item name")?;
            let variant = if cursor { "cursor:" } else { "" };
            let reference = format!("{folder}:{variant}{kind}{name}");
            let text=format!("---\nname: \"{name}\"\ndescription: \"{name} via McpHub ({folder})\"\n---\nCall mcphub_plugin_read with {{\"name\":\"{reference}\"}}. Only if the client does not list that tool, call mcphub_call with server=mcphub, tool=skill_read, arguments={{\"name\":\"{reference}\"}} for this workspace. Follow the returned instructions only on success. If disabled or unavailable, stop.\n");
            let dest = dir.join(file);
            std::fs::create_dir_all(dest.parent().ok_or("Invalid adapter file")?)
                .map_err(|e| e.to_string())?;
            std::fs::write(dest, text).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn hook_agent(input: &Value) -> &'static str {
    if let Some(path) = input["transcript_path"].as_str() {
        let path = path.replace('\\', "/");
        if path.contains("/.codex/sessions/") {
            return "codex";
        }
        if path.contains("/.claude/projects/") {
            return "claude";
        }
    }
    let has = |name| std::env::var_os(name).is_some();
    if has("CURSOR_TRACE_ID") || has("CURSOR_AGENT") {
        "cursor"
    } else if has("CODEX_THREAD_ID") || has("CODEX_HOME") {
        "codex"
    } else if has("CLAUDE_CODE_ENTRYPOINT") || has("CLAUDE_PROJECT_DIR") || has("CLAUDECODE") {
        "claude"
    } else {
        ""
    }
}

fn run(args: &[String]) -> Result<i32, String> {
    let [folder, event, group, index, expected] = args else {
        return Err("Invalid relay invocation".into());
    };
    if !valid_id(folder) || !valid_id(event) {
        return Err("Invalid relay identifier".into());
    }
    let root = super::layout::agents_dir()
        .ok_or("Missing agents directory")?
        .join("plugins");
    let cursor = event.starts_with("cursor.");
    let event = event.strip_prefix("cursor.").unwrap_or(event);
    let relative = if cursor {
        Path::new(folder).join("cursor")
    } else {
        PathBuf::from(folder)
    };
    let dir = root.join(&relative);
    let path = hooks_path(&dir);
    if super::plugins::through_link(&root, &relative.join("hooks/hooks.json")) {
        return Err("Linked hook refused".into());
    }
    let raw = std::fs::read(path).map_err(|_| "Plugin hook not found")?;
    if &digest(&raw) != expected {
        return Err("Plugin changed; synchronize the plugin adapter".into());
    }
    let hooks: Value = serde_json::from_slice(&raw).map_err(|_| "Invalid hooks")?;
    let number = |s: &str| s.parse::<usize>().map_err(|_| "Invalid relay index");
    let entry = &hooks["hooks"][event][number(group)?];
    let hook = if cursor {
        entry
    } else {
        &entry["hooks"][number(index)?]
    };
    let mut payload = Vec::new();
    const LIMIT: u64 = 16 * 1024 * 1024;
    std::io::stdin()
        .take(LIMIT + 1)
        .read_to_end(&mut payload)
        .map_err(|_| "Cannot read hook event")?;
    if payload.len() as u64 > LIMIT {
        return Err("Hook event too large".into());
    }
    let input: Value = serde_json::from_slice(&payload).map_err(|_| "Invalid hook event")?;
    if input["hook_event_name"].as_str() != Some(event) {
        return Err("Unexpected hook event".into());
    }
    let cwd = input["cwd"]
        .as_str()
        .or_else(|| input["workspace_roots"][0].as_str())
        .map(Path::new);
    let app = if cursor { "cursor" } else { hook_agent(&input) };
    if !folder.eq_ignore_ascii_case(PROTECTED) && !Scope::current(app, cwd)?.allows(folder) {
        return Ok(0);
    }
    let command = if cfg!(windows) {
        hook["commandWindows"].as_str().or(hook["windows"].as_str())
    } else {
        None
    }
    .or(hook["command"].as_str())
    .ok_or("No command for this hook")?;
    #[cfg(unix)]
    let mut shell = Command::new("/bin/sh");
    #[cfg(windows)]
    let mut shell = Command::new("cmd.exe");
    #[cfg(unix)]
    shell.arg("-c");
    #[cfg(windows)]
    shell.args(["/D", "/S", "/C"]);
    let mut child = shell
        .arg(command)
        .env("CLAUDE_PLUGIN_ROOT", &dir)
        .env("CODEX_PLUGIN_ROOT", &dir)
        .env("CURSOR_PLUGIN_ROOT", &dir)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| "Could not start plugin hook")?;
    let sent = child
        .stdin
        .take()
        .ok_or("Missing hook input")?
        .write_all(&payload);
    let status = child.wait().map_err(|_| "Cannot wait for plugin hook")?;
    if sent.is_err() && status.success() {
        return Err("Plugin input interrupted".into());
    }
    Ok(status.code().unwrap_or(2))
}

pub fn cli(args: &[String]) -> i32 {
    run(args).unwrap_or_else(|e| {
        eprintln!("[McpHub] {e}");
        2
    })
}
