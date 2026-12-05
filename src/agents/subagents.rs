//! Subagents (`subagents/*.md`) in the agents folder, synced to Claude Code (`~/.claude/agents/`)
//! and Cursor (`~/.cursor/agents/`).
//!
//! Each file is Markdown with YAML frontmatter (`--- ... ---`) followed by the subagent's system
//! prompt. Both Claude Code and Cursor read that format, with two differences McpHub adapts when
//! generating each tool's copy:
//! - Cursor model IDs (such as `composer-2.5[fast=false]` or `grok-4.7[fast=false]`) are not
//!   valid Claude Code models: Claude Code receives `claude_model` when set, a Claude model ID
//!   (`inherit`, `sonnet`, `opus`, `haiku`, `claude-*`) as written, or no `model` line (inherit).
//! - Cursor's `readonly: true` maps to Claude Code's `disallowedTools: Edit, Write, NotebookEdit`
//!   (unless `disallowedTools` or `tools` is already declared), and `is_background: true` maps to
//!   Claude Code's `background: true`.

use std::path::{Path, PathBuf};

/// Folder name inside the agents directory (`~/.McpHub/agents/subagents`).
pub const DIR_NAME: &str = "subagents";

/// One subagent definition read from a Markdown file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subagent {
    /// Subagent identifier (from frontmatter `name`, falling back to the filename stem).
    pub name: String,
    /// Filename on disk (e.g. `verifier.md`).
    pub file_name: String,
    /// Full path to the source `.md` file.
    pub path: PathBuf,
    pub description: String,
    pub model: Option<String>,
    pub claude_model: Option<String>,
    pub readonly: bool,
    pub is_background: bool,
    pub tools: Option<String>,
    pub disallowed_tools: Option<String>,
    /// Full raw file contents as stored on disk.
    pub raw: String,
}

/// An unmanaged subagent discovered directly in `~/.cursor/agents/` or `~/.claude/agents/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSubagent {
    pub subagent: Subagent,
    pub in_claude: bool,
    pub in_cursor: bool,
}

/// Result of importing existing subagents from `~/.cursor/agents/` and `~/.claude/agents/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportOutcome {
    pub imported: Vec<String>,
    pub skipped: Vec<String>,
}

/// Valid filename stem for a subagent (no path separators, no leading dot).
fn is_subagent_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    !name.starts_with('.')
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// Splits a Markdown document into `(frontmatter_lines, body_with_leading_newlines)`.
/// Returns `None` if the document does not start with a closed `---` YAML frontmatter block.
fn split_frontmatter(raw: &str) -> Option<(Vec<&str>, &str)> {
    let normalized = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let rest = normalized
        .strip_prefix("---\n")
        .or_else(|| normalized.strip_prefix("---\r\n"))?;
    let mut offset = 0usize;
    let mut lines = Vec::new();
    for segment in rest.split_inclusive('\n') {
        let trimmed = segment.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            let body = &rest[offset + segment.len()..];
            return Some((lines, body));
        }
        lines.push(trimmed);
        offset += segment.len();
    }
    // Frontmatter closed on the very last line without trailing newline.
    if rest[offset..].trim_end_matches('\r') == "---" {
        return Some((lines, ""));
    }
    None
}

/// Groups YAML frontmatter lines into `(key, value_text, raw_lines)` entries, keeping multi-line
/// continuations (indented lines following a `key:`) together with their key.
fn parse_entries<'a>(lines: &[&'a str]) -> Vec<(String, String, Vec<&'a str>)> {
    let mut entries: Vec<(String, String, Vec<&'a str>)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        if !is_indented {
            if let Some((key_raw, val_raw)) = line.split_once(':') {
                let key = key_raw.trim().to_string();
                let mut raw_block = vec![line];
                let mut val_parts: Vec<String> = Vec::new();
                let inline = val_raw.trim();
                if !inline.is_empty() && !matches!(inline, ">" | "|" | ">-" | "|-") {
                    val_parts.push(unquote_yaml_scalar(inline));
                }
                i += 1;
                while i < lines.len() {
                    let next = lines[i];
                    if next.starts_with(' ') || next.starts_with('\t') || next.trim().is_empty() {
                        if !next.trim().is_empty() {
                            val_parts.push(next.trim().to_string());
                        }
                        raw_block.push(next);
                        i += 1;
                    } else {
                        break;
                    }
                }
                entries.push((key, val_parts.join(" ").trim().to_string(), raw_block));
                continue;
            }
        }
        i += 1;
    }
    entries
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_bool(val: &str) -> bool {
    matches!(val.trim().to_ascii_lowercase().as_str(), "true" | "yes")
}

/// Parses one subagent Markdown file on disk.
pub fn parse_file(path: &Path) -> Option<Subagent> {
    if !is_subagent_file(path) {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let file_name = path.file_name()?.to_string_lossy().to_string();
    let stem = path.file_stem()?.to_string_lossy().to_string();
    Some(parse_str(path, &file_name, &stem, raw))
}

fn parse_str(path: &Path, file_name: &str, stem: &str, raw: String) -> Subagent {
    let mut name = stem.to_string();
    let mut description = String::new();
    let mut model = None;
    let mut claude_model = None;
    let mut readonly = false;
    let mut is_background = false;
    let mut tools = None;
    let mut disallowed_tools = None;

    if let Some((fm_lines, _)) = split_frontmatter(&raw) {
        for (key, value, _) in parse_entries(&fm_lines) {
            match key.as_str() {
                "name" if !value.is_empty() => name = value,
                "description" => description = value,
                "model" if !value.is_empty() => model = Some(value),
                "claude_model" if !value.is_empty() => claude_model = Some(value),
                "readonly" => readonly = parse_bool(&value),
                "is_background" | "background" => is_background = parse_bool(&value),
                "tools" if !value.is_empty() => tools = Some(value),
                "disallowedTools" if !value.is_empty() => disallowed_tools = Some(value),
                _ => {}
            }
        }
    }

    Subagent {
        name,
        file_name: file_name.to_string(),
        path: path.to_path_buf(),
        description,
        model,
        claude_model,
        readonly,
        is_background,
        tools,
        disallowed_tools,
        raw,
    }
}

/// Lists all subagents inside `<agents_dir>/subagents/`, sorted by filename.
pub fn list(agents_dir: &Path) -> Vec<Subagent> {
    let dir = agents_dir.join(DIR_NAME);
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_subagent_file(path))
        .collect();
    files.sort();
    files.iter().filter_map(|p| parse_file(p)).collect()
}

/// Finds a managed subagent by its `name` (or filename stem).
pub fn find(agents_dir: &Path, name: &str) -> Option<Subagent> {
    let all = list(agents_dir);
    all.into_iter().find(|sub| {
        sub.name == name
            || Path::new(&sub.file_name)
                .file_stem()
                .and_then(|s| s.to_str())
                == Some(name)
    })
}

/// Whether `model` is accepted natively by Claude Code subagents
/// (`https://code.claude.com/docs/en/sub-agents`: `sonnet`, `opus`, `haiku`, `inherit`, or a
/// Claude model identifier).
pub fn is_claude_model(model: &str) -> bool {
    let trimmed = model.trim().to_ascii_lowercase();
    matches!(trimmed.as_str(), "inherit" | "sonnet" | "opus" | "haiku")
        || trimmed.starts_with("claude-")
}

/// Renders a subagent file for a specific target tool (`"cursor"` or `"claude"`).
///
/// - For `"cursor"`: preserves the source file verbatim unless a `claude_model` helper field is
///   present (which is stripped), so existing `~/.cursor/agents/*.md` files match byte-for-byte
///   and adopt cleanly without diff.
/// - For `"claude"`: adapts frontmatter so Claude Code loads it cleanly:
///   - `claude_model` (if set) or a Claude-compatible `model` is emitted; Cursor-only model IDs
///     are omitted so Claude Code inherits the session model cleanly.
///   - `readonly: true` becomes `disallowedTools: Edit, Write, NotebookEdit` when neither
///     `disallowedTools` nor `tools` is already specified.
///   - `is_background: true` becomes `background: true`.
///   - `name` and `description` are always present (required by Claude Code).
pub fn render_for_tool(subagent: &Subagent, tool: &str) -> String {
    match tool {
        "claude" => render_for_claude(subagent),
        _ => render_for_cursor(subagent),
    }
}

fn render_for_cursor(subagent: &Subagent) -> String {
    let Some((fm_lines, body)) = split_frontmatter(&subagent.raw) else {
        return subagent.raw.clone();
    };
    let entries = parse_entries(&fm_lines);
    if !entries.iter().any(|(k, _, _)| k == "claude_model") {
        return subagent.raw.clone();
    }
    let mut out = String::from("---\n");
    for (key, _, raw_block) in entries {
        if key == "claude_model" {
            continue;
        }
        for line in raw_block {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("---\n");
    out.push_str(body);
    out
}

fn render_for_claude(subagent: &Subagent) -> String {
    let Some((fm_lines, body)) = split_frontmatter(&subagent.raw) else {
        // No frontmatter in source: synthesize the minimal valid Claude Code header.
        let desc = if subagent.description.is_empty() {
            subagent.name.as_str()
        } else {
            subagent.description.as_str()
        };
        return format!(
            "---\nname: {}\ndescription: {}\n---\n\n{}",
            subagent.name, desc, subagent.raw
        );
    };

    let entries = parse_entries(&fm_lines);
    let has_name = entries.iter().any(|(k, v, _)| k == "name" && !v.is_empty());
    let has_desc = entries
        .iter()
        .any(|(k, v, _)| k == "description" && !v.is_empty());
    let has_disallowed = entries.iter().any(|(k, _, _)| k == "disallowedTools");
    let has_tools = entries.iter().any(|(k, _, _)| k == "tools");
    let has_background = entries.iter().any(|(k, _, _)| k == "background");

    let chosen_model: Option<&str> = subagent
        .claude_model
        .as_deref()
        .or_else(|| subagent.model.as_deref().filter(|m| is_claude_model(m)));

    let mut out = String::from("---\n");
    if !has_name {
        out.push_str(&format!("name: {}\n", subagent.name));
    }
    if !has_desc {
        out.push_str(&format!("description: {}\n", subagent.name));
    }

    let mut emitted_model = false;
    for (key, value, raw_block) in &entries {
        match key.as_str() {
            "claude_model" => {
                if !emitted_model {
                    if let Some(m) = chosen_model {
                        out.push_str(&format!("model: {}\n", m));
                        emitted_model = true;
                    }
                }
            }
            "model" => {
                if !emitted_model {
                    if let Some(m) = chosen_model {
                        out.push_str(&format!("model: {}\n", m));
                        emitted_model = true;
                    }
                }
            }
            "readonly" => {
                if parse_bool(value) && !has_disallowed && !has_tools {
                    out.push_str("disallowedTools: Edit, Write, NotebookEdit\n");
                }
            }
            "is_background" => {
                if parse_bool(value) && !has_background {
                    out.push_str("background: true\n");
                }
            }
            _ => {
                for line in raw_block {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    out.push_str("---\n");
    out.push_str(body);
    out
}

/// Discovers unmanaged subagents in `~/.cursor/agents/` and `~/.claude/agents/` that are not
/// already present in `<agents_dir>/subagents/`.
pub fn external(agents_dir: &Path, home: &Path, claude: &Path) -> Vec<ExternalSubagent> {
    let managed: Vec<String> = list(agents_dir).into_iter().map(|s| s.file_name).collect();
    let cursor_dir = home.join(".cursor").join("agents");
    let claude_dir = claude.join("agents");

    let read_dir_md = |dir: &Path| -> Vec<Subagent> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_subagent_file(p))
            .collect();
        files.sort();
        files.iter().filter_map(|p| parse_file(p)).collect()
    };

    let cursor_list = read_dir_md(&cursor_dir);
    let claude_list = read_dir_md(&claude_dir);

    let mut out: Vec<ExternalSubagent> = Vec::new();
    for sub in cursor_list {
        if managed.contains(&sub.file_name) {
            continue;
        }
        let in_claude = claude_list.iter().any(|c| c.file_name == sub.file_name);
        out.push(ExternalSubagent {
            subagent: sub,
            in_claude,
            in_cursor: true,
        });
    }
    for sub in claude_list {
        if managed.contains(&sub.file_name)
            || out.iter().any(|e| e.subagent.file_name == sub.file_name)
        {
            continue;
        }
        out.push(ExternalSubagent {
            subagent: sub,
            in_claude: true,
            in_cursor: false,
        });
    }
    out.sort_by(|a, b| a.subagent.file_name.cmp(&b.subagent.file_name));
    out
}

/// Copies unmanaged subagents from `~/.cursor/agents/` and `~/.claude/agents/` into
/// `<agents_dir>/subagents/` without overwriting any file already stored there.
pub fn import_existing(
    agents_dir: &Path,
    home: &Path,
    claude: &Path,
) -> Result<ImportOutcome, String> {
    let target_dir = agents_dir.join(DIR_NAME);
    let found = external(agents_dir, home, claude);
    if found.is_empty() {
        return Ok(ImportOutcome::default());
    }
    std::fs::create_dir_all(&target_dir).map_err(|e| format!("{}: {}", target_dir.display(), e))?;
    let mut outcome = ImportOutcome::default();
    for ext in found {
        let dest = target_dir.join(&ext.subagent.file_name);
        if dest.exists() {
            outcome.skipped.push(ext.subagent.name);
            continue;
        }
        std::fs::write(&dest, &ext.subagent.raw)
            .map_err(|e| format!("{}: {}", dest.display(), e))?;
        outcome.imported.push(ext.subagent.name);
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mcphub-subagents-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn renders_cursor_subagent_verbatim_and_adapts_frontmatter_for_claude() {
        let raw = "\
---
name: i18n-checker
description: Controls translations across languages.
model: composer-2.5[fast=false]
readonly: true
is_background: true
---

Check every locale file and report missing keys.
";
        let sub = parse_str(
            Path::new("/tmp/i18n-checker.md"),
            "i18n-checker.md",
            "i18n-checker",
            raw.to_string(),
        );
        assert_eq!(sub.name, "i18n-checker");
        assert_eq!(sub.model.as_deref(), Some("composer-2.5[fast=false]"));
        assert!(sub.readonly);
        assert!(sub.is_background);

        // Cursor copy is byte-for-byte identical so existing ~/.cursor/agents files adopt cleanly.
        assert_eq!(render_for_tool(&sub, "cursor"), raw);

        // Claude copy strips Cursor model, maps readonly -> disallowedTools and is_background -> background.
        let claude = render_for_tool(&sub, "claude");
        assert!(claude.contains("name: i18n-checker\n"));
        assert!(claude.contains("description: Controls translations across languages.\n"));
        assert!(!claude.contains("composer-2.5"));
        assert!(!claude.contains("model:"));
        assert!(!claude.contains("readonly:"));
        assert!(claude.contains("disallowedTools: Edit, Write, NotebookEdit\n"));
        assert!(claude.contains("background: true\n"));
        assert!(claude.ends_with("\nCheck every locale file and report missing keys.\n"));
    }

    #[test]
    fn claude_model_override_and_native_claude_models_are_preserved() {
        let raw = "\
---
name: reviewer
description: Reviews PRs.
model: grok-4.7[fast=false]
claude_model: opus
readonly: true
---

Body.
";
        let sub = parse_str(
            Path::new("/tmp/reviewer.md"),
            "reviewer.md",
            "reviewer",
            raw.to_string(),
        );
        let cursor = render_for_tool(&sub, "cursor");
        assert!(cursor.contains("model: grok-4.7[fast=false]\n"));
        assert!(!cursor.contains("claude_model:"));

        let claude = render_for_tool(&sub, "claude");
        assert!(claude.contains("model: opus\n"));
        assert!(!claude.contains("grok-4.7"));
        assert!(!claude.contains("claude_model:"));

        // Native Claude model stays for both tools.
        let native = parse_str(
            Path::new("/tmp/helper.md"),
            "helper.md",
            "helper",
            "---\nname: helper\ndescription: Fast helper\nmodel: sonnet\n---\n\nHi.\n".into(),
        );
        assert!(render_for_tool(&native, "claude").contains("model: sonnet\n"));
        assert!(is_claude_model("inherit"));
        assert!(is_claude_model("claude-sonnet-4-6"));
        assert!(!is_claude_model("composer-2.5[fast=false]"));
    }

    #[test]
    fn imports_external_subagents_from_cursor_and_claude_without_overwriting() {
        let root = temp_dir("import");
        let agents = root.join("agents");
        let home = root.join("home");
        let claude = home.join(".claude");
        std::fs::create_dir_all(agents.join(DIR_NAME)).unwrap();
        std::fs::create_dir_all(home.join(".cursor/agents")).unwrap();
        std::fs::create_dir_all(claude.join("agents")).unwrap();

        std::fs::write(
            home.join(".cursor/agents/verifier.md"),
            "---\nname: verifier\ndescription: Cursor verifier\n---\n\nVerify.\n",
        )
        .unwrap();
        std::fs::write(
            claude.join("agents/auditor.md"),
            "---\nname: auditor\ndescription: Claude auditor\n---\n\nAudit.\n",
        )
        .unwrap();
        // Already managed: must not be overwritten or listed as external.
        std::fs::write(
            agents.join(DIR_NAME).join("existing.md"),
            "---\nname: existing\ndescription: Managed\n---\n\nMine.\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".cursor/agents/existing.md"),
            "---\nname: existing\ndescription: External\n---\n\nOther.\n",
        )
        .unwrap();

        let ext = external(&agents, &home, &claude);
        let ext_names: Vec<&str> = ext.iter().map(|e| e.subagent.name.as_str()).collect();
        assert_eq!(ext_names, vec!["auditor", "verifier"]);

        let outcome = import_existing(&agents, &home, &claude).unwrap();
        assert_eq!(outcome.imported, vec!["auditor", "verifier"]);
        assert!(outcome.skipped.is_empty());
        assert!(agents.join(DIR_NAME).join("verifier.md").is_file());
        assert!(agents.join(DIR_NAME).join("auditor.md").is_file());
        assert!(
            std::fs::read_to_string(agents.join(DIR_NAME).join("existing.md"))
                .unwrap()
                .contains("Mine.")
        );

        // Second import finds nothing left to import.
        assert!(external(&agents, &home, &claude).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
