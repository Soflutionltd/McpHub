//! `agents/catalog.json` : tout ce que le dossier des agents fournit et où c'est déployé,
//! réécrit par `agents setup` et `agents sync` (seulement quand il change). Une entrée par
//! règle, skill, plugin et serveur MCP :
//!
//! - `type` : `rule`, `skill`, `plugin` ou `mcp` ;
//! - `origin` : `perso` (écrit ici), `vendor` (importé, gardé tel quel) ou `external` (dans
//!   `~/.claude/skills` ou `~/.cursor/skills` mais pas d'ici, laissé à l'outil qui l'a
//!   installé : `managed_by` vaut `npx skills` d'après son fichier de verrou, ou `npm` pour un
//!   lien vers un paquet) ;
//! - `version`, `source`, `url` : pour les éléments de tiers, d'où ils viennent ;
//! - `targets` : `claude_code`, `cursor`, `claude_app` (true quand c'est déployé) ;
//! - `cursor_via` (plugins) : `claude_code` quand Cursor importe le plugin de Claude Code,
//!   `cursor_variant` quand il reçoit le dossier `cursor/` ;
//! - `updated` : date du fichier le plus récent de l'élément ;
//! - `status` : `ok` (déployé dans chaque outil branché), `partial` ou `not_deployed`.
//!
//! Les serveurs MCP sont lus dans la configuration de McpHub, par leur nom seulement : leurs
//! arguments et leur environnement peuvent contenir des secrets et ne sont jamais copiés.
//!
//! Le format, l'ordre des clés et `generated_by` sont ceux de MemoryPilot, qui écrit le même
//! fichier : une différence et chaque outil le réécrirait après l'autre.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub struct Ctx<'a> {
    pub home: &'a Path,
    pub agents: &'a Path,
    pub claude: &'a Path,
    /// Outils branchés par `agents setup` (`claude`, `cursor`, ...).
    pub tools: &'a [String],
    /// Le dossier est à l'ancien emplacement, où MemoryPilot (4.19 et avant) écrit le même
    /// fichier.
    pub beside_memorypilot: bool,
}

fn read_json(path: &Path) -> Option<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

fn links_to(link: &Path, target: &Path) -> bool {
    match (link.canonicalize(), target.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Date (AAAA-MM-JJ) du fichier le plus récent sous `path`. `path` lui-même peut être un
/// lien ; les liens qu'il contient ne sont pas suivis (un lien vers un dossier parent ne
/// finirait jamais).
fn updated(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mut newest = if meta.is_dir() {
        None
    } else {
        meta.modified().ok()
    };
    let mut stack = if meta.is_dir() {
        vec![path.to_path_buf()]
    } else {
        Vec::new()
    };
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                newest = Some(newest.map_or(modified, |n: std::time::SystemTime| n.max(modified)));
            }
        }
    }
    newest.map(super::local_date)
}

fn sorted_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// Schéma, hôte et port de l'URL d'un serveur, rien d'autre : son utilisateur, son mot de
/// passe, son chemin, sa requête et son fragment peuvent contenir un jeton. `None` pour ce
/// qui n'est pas une URL absolue avec un hôte.
fn server_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    (!host.is_empty()).then(|| format!("{}://{}", scheme.to_ascii_lowercase(), host))
}

/// L'URL d'un dépôt sans l'utilisateur ni le mot de passe de son autorité
/// (`https://token@github.com/...`) : le chemin nomme le dépôt.
pub(crate) fn without_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].rsplit_once('@') {
        Some((_, host)) => format!("{}://{}{}", scheme, host, &rest[end..]),
        None => url.to_string(),
    }
}

/// `name@1.2.3` ou `@scope/name@1.2.3`, comme npx et uvx les prennent.
fn is_versioned_package(arg: &str) -> bool {
    if arg.starts_with('-') {
        return false;
    }
    let body = match arg.strip_prefix('@') {
        Some(scoped) => match scoped.split_once('/') {
            Some((_, rest)) => rest,
            None => return false,
        },
        None => arg,
    };
    match body.split_once('@') {
        Some((name, version)) => {
            !name.is_empty()
                && !name.contains('/')
                && version.chars().next().is_some_and(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

impl Ctx<'_> {
    fn wired(&self, tool: &str) -> bool {
        self.tools.iter().any(|t| t == tool)
    }

    /// Claude Desktop ne lit aucun dossier de skills : son agent les demande à McpHub
    /// (`skills_list`, `skill_read`) dès que sa config a le serveur McpHub. MemoryPilot les
    /// lui servait par MCP (`get_agent_skill`) et ne le fait plus depuis sa version 4.20. À
    /// l'ancien emplacement, la valeur reste celle que MemoryPilot 4.19 écrit dans le même
    /// fichier, sinon les deux le réécriraient l'un après l'autre.
    fn claude_app_reads_skills(&self) -> bool {
        self.claude_app_has_server(if self.beside_memorypilot {
            "MemoryPilot"
        } else {
            "McpHub"
        })
    }

    fn claude_app_has_server(&self, name: &str) -> bool {
        read_json(
            &self
                .home
                .join("Library/Application Support/Claude/claude_desktop_config.json"),
        )
        .is_some_and(|v| v["mcpServers"].get(name).is_some())
    }

    fn status(&self, targets: &Value) -> &'static str {
        let expected: Vec<&str> = [("claude", "claude_code"), ("cursor", "cursor")]
            .iter()
            .filter(|(tool, _)| self.wired(tool))
            .map(|(_, key)| *key)
            .collect();
        let deployed = expected.iter().filter(|k| targets[**k] == true).count();
        match (deployed, expected.len()) {
            (_, 0) => "not_deployed",
            (d, n) if d == n => "ok",
            (0, _) => "not_deployed",
            _ => "partial",
        }
    }

    fn entry(
        &self,
        kind: &str,
        name: &str,
        origin: &str,
        path: &Path,
        targets: Value,
        extra: Value,
    ) -> Value {
        let mut item = json!({
            "type": kind,
            "name": name,
            "origin": origin,
            "version": Value::Null,
            "source": Value::Null,
            "url": Value::Null,
            "path": path.strip_prefix(self.agents).map(|p| p.display().to_string()).unwrap_or_else(|_| path.display().to_string()),
            "targets": targets,
            "updated": updated(path),
        });
        if let (Some(item), Some(extra)) = (item.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                item.insert(k.clone(), v.clone());
            }
        }
        let status = self.status(&item["targets"]);
        item["status"] = json!(status);
        item
    }

    fn rule(&self) -> Option<Value> {
        let rules = self.agents.join("rules/AGENTS.md");
        if !rules.is_file() {
            return None;
        }
        let claude_md = std::fs::read_to_string(self.claude.join("CLAUDE.md")).unwrap_or_default();
        let targets = json!({
            "claude_code": claude_md.contains(&rules.display().to_string()),
            "cursor": self.home.join(".cursor/rules/agents.mdc").is_file(),
            "claude_app": false,
        });
        Some(self.entry("rule", "AGENTS.md", "perso", &rules, targets, json!({})))
    }

    fn skills(&self, folder: &str, origin: &str, app: bool) -> Vec<Value> {
        sorted_dirs(&self.agents.join(folder))
            .into_iter()
            .filter(|dir| dir.join("SKILL.md").is_file())
            .map(|dir| {
                let name = dir.file_name().unwrap_or_default().to_string_lossy().to_string();
                let claude_code = links_to(&self.claude.join("skills").join(&name), &dir);
                // Cursor lit ~/.claude/skills aussi bien que ~/.agents/skills.
                let cursor = self.wired("cursor") && (claude_code || links_to(&self.home.join(".agents/skills").join(&name), &dir));
                let targets = json!({
                    "claude_code": claude_code,
                    "cursor": cursor,
                    "claude_app": app,
                });
                let extra = if origin == "vendor" {
                    match super::vendor::read_source(&dir) {
                        Some(source) => json!({ "source": source.repo, "version": source.commit.chars().take(7).collect::<String>() }),
                        None => json!({ "source": "import manuel (voir vendor/README.md)" }),
                    }
                } else {
                    json!({})
                };
                self.entry("skill", &name, origin, &dir, targets, extra)
            })
            .collect()
    }

    /// Skills de `~/.claude/skills` et `~/.cursor/skills` qui ne viennent pas du dossier des
    /// agents : installés par un autre outil, listés pour être connus, jamais copiés. Leur
    /// chemin reste absolu.
    fn external_skills(&self) -> Vec<Value> {
        let lock = read_json(&self.home.join(".agents/.skill-lock.json")).unwrap_or(Value::Null);
        let agents = self
            .agents
            .canonicalize()
            .unwrap_or_else(|_| self.agents.to_path_buf());
        let in_claude: Vec<PathBuf> = sorted_dirs(&self.claude.join("skills"));
        let in_cursor: Vec<PathBuf> = sorted_dirs(&self.home.join(".cursor/skills"));
        let mut names: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for dir in in_claude.iter().chain(&in_cursor) {
            let name = dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let target = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            if !dir.join("SKILL.md").is_file()
                || target.starts_with(&agents)
                || names.contains(&name)
            {
                continue;
            }
            let package = target
                .iter()
                .skip_while(|part| *part != "node_modules")
                .nth(1)
                .map(|part| part.to_string_lossy().to_string());
            let (source, managed_by) = match (lock["skills"][&name]["source"].as_str(), package) {
                (Some(source), _) => (Some(source.to_string()), Some("npx skills")),
                (None, Some(package)) => (Some(package), Some("npm")),
                (None, None) => (None, None),
            };
            let targets = json!({ "claude_code": in_claude.contains(dir), "cursor": self.wired("cursor"), "claude_app": false });
            out.push(self.entry(
                "skill",
                &name,
                "external",
                dir,
                targets,
                json!({ "source": source, "managed_by": managed_by }),
            ));
            names.push(name);
        }
        out
    }

    fn plugins(&self, app: bool) -> Vec<Value> {
        let installed =
            read_json(&self.claude.join("plugins/installed_plugins.json")).unwrap_or(Value::Null);
        let root = self.agents.join("plugins");
        let marketplace = super::plugins::marketplace_id(&root);
        super::plugins::list(&root)
            .into_iter()
            .map(|p| {
                let source = super::plugins::read_source(&p.dir);
                let claude_code = installed["plugins"].get(format!("{}@{}", p.name, marketplace)).is_some();
                let cursor_variant = p.cursor_dir.as_ref().is_some_and(|c| {
                    let link = self.home.join(".cursor/plugins/local").join(&p.name);
                    let relayed = self.agents.join("plugins").join(super::plugin_servers::DELIVERED_DIR)
                        .join(p.dir.file_name().unwrap_or_default()).join(super::plugins::CURSOR_DIR);
                    links_to(&link, c) || links_to(&link, &relayed)
                });
                // Cursor importe les plugins de Claude Code (réglage des tiers) : avec les deux
                // branchés, cet import est sa seule copie.
                let cursor_via = if cursor_variant {
                    Some("cursor_variant")
                } else if self.wired("cursor") && claude_code {
                    Some("claude_code")
                } else {
                    None
                };
                let targets = json!({
                    "claude_code": claude_code,
                    "cursor": cursor_via.is_some(),
                    "claude_app": app,
                });
                let extra = json!({
                    "cursor_via": cursor_via,
                    "version": (!p.version.is_empty()).then_some(p.version.clone()),
                    "source": source.as_ref().map(|s| format!("git {}", &s.commit[..s.commit.len().min(7)])),
                    "url": source.as_ref().map(|s| without_userinfo(&s.repo)),
                });
                self.entry("plugin", &p.name, if source.is_some() { "vendor" } else { "perso" }, &p.dir, targets, extra)
            })
            .collect()
    }

    /// Serveurs MCP de McpHub, par leur nom seulement (arguments et environnement ne sont jamais recopiés).
    fn mcp_servers(&self) -> Vec<Value> {
        let Some(config) = read_json(&self.home.join(".mcphub/config.json")) else {
            return Vec::new();
        };
        let Some(servers) = config.get("servers").and_then(|s| s.as_object()) else {
            return Vec::new();
        };
        let own = self.home.join("Cursor").display().to_string();
        let app = self.claude_app_has_server("McpHub");
        let mut out: Vec<Value> = servers
            .iter()
            .map(|(name, server)| {
                let command = server["command"].as_str().unwrap_or("");
                let args: Vec<&str> = server["args"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                let url = server["url"].as_str().and_then(server_origin);
                // Un paquet publié écrit `name@version` parmi les arguments.
                let package = args.iter().find(|a| is_versioned_package(a));
                let perso = command.starts_with(&own)
                    || args.iter().any(|a| a.starts_with(&own))
                    || command.contains("/.local/bin/");
                let (version, source) = match package {
                    Some(p) => {
                        let at = p.rfind('@').unwrap_or(p.len());
                        (Some(p[at + 1..].to_string()), Some(p[..at].to_string()))
                    }
                    None => (
                        None,
                        Some(
                            Path::new(command)
                                .file_name()
                                .map(|f| f.to_string_lossy().to_string())
                                .unwrap_or_default(),
                        ),
                    ),
                };
                json!({
                    "type": "mcp",
                    "name": name,
                    "origin": if perso { "perso" } else { "vendor" },
                    "version": version,
                    "source": if url.is_some() { Value::Null } else { json!(source) },
                    "url": url,
                    "path": Value::Null,
                    // Servi par McpHub aux clients qui l'ont ; rien quand il est désactivé.
                    "targets": {
                        "claude_code": server["disabled"] != true,
                        "cursor": server["disabled"] != true,
                        "claude_app": server["disabled"] != true && app,
                    },
                    "via": "McpHub",
                    "updated": Value::Null,
                    "status": if server["disabled"] == true { "disabled" } else { "ok" },
                })
            })
            .collect();
        out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        out
    }

    fn subagents(&self) -> Vec<Value> {
        let mut out: Vec<Value> = super::subagents::list(self.agents)
            .into_iter()
            .map(|sub| {
                let claude_path = self.claude.join("agents").join(&sub.file_name);
                let cursor_path = self.home.join(".cursor/agents").join(&sub.file_name);
                let claude_code = claude_path.is_file();
                let cursor = cursor_path.is_file();
                let targets = json!({
                    "claude_code": claude_code,
                    "cursor": cursor,
                    "claude_app": false,
                });
                let extra = json!({
                    "description": (!sub.description.is_empty()).then_some(sub.description.clone()),
                    "model": sub.model.clone(),
                    "claude_model": sub.claude_model.clone(),
                    "readonly": sub.readonly,
                });
                self.entry("subagent", &sub.name, "perso", &sub.path, targets, extra)
            })
            .collect();
        for ext in super::subagents::external(self.agents, self.home, self.claude) {
            let targets = json!({
                "claude_code": ext.in_claude,
                "cursor": ext.in_cursor,
                "claude_app": false,
            });
            let extra = json!({
                "description": (!ext.subagent.description.is_empty()).then_some(ext.subagent.description.clone()),
                "model": ext.subagent.model.clone(),
                "readonly": ext.subagent.readonly,
            });
            out.push(self.entry(
                "subagent",
                &ext.subagent.name,
                "external",
                &ext.subagent.path,
                targets,
                extra,
            ));
        }
        out
    }

    pub fn render(&self) -> String {
        let app = self.claude_app_reads_skills();
        let mut items: Vec<Value> = self.rule().into_iter().collect();
        items.extend(self.skills("skills", "perso", app));
        items.extend(self.skills("vendor", "vendor", app));
        items.extend(self.external_skills());
        items.extend(self.subagents());
        // Un plugin entier n'arrive pas dans Claude Desktop : McpHub n'y sert que ses skills.
        items.extend(self.plugins(app && self.beside_memorypilot));
        items.extend(self.mcp_servers());
        let doc = json!({
            "generated_by": "MemoryPilot --sync-agents",
            "tools": self.tools,
            "items": items,
        });
        serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seuls_les_paquets_versionnes() {
        assert!(is_versioned_package(
            "@modelcontextprotocol/server-github@2025.4.8"
        ));
        assert!(is_versioned_package("mcp-remote@0.1.18"));
        assert!(!is_versioned_package("-y"));
        assert!(!is_versioned_package("@scope/name"));
        assert!(!is_versioned_package("https://mcp.example.com/sse"));
        assert!(!is_versioned_package("user@host"));
    }

    #[cfg(unix)]
    #[test]
    fn la_date_ne_suit_pas_les_liens_vers_des_dossiers() {
        let dir =
            std::env::temp_dir().join(format!("mcphub-catalog-updated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/file.md"), "x").unwrap();
        // Deux liens qui remontent au sommet : suivis, le parcours visiterait 2^n dossiers.
        std::os::unix::fs::symlink(&dir, dir.join("sub/a")).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("sub/b")).unwrap();
        let today = crate::agents::local_date(std::time::SystemTime::now());
        assert_eq!(updated(&dir), Some(today.clone()));
        assert_eq!(updated(&dir.join("sub/file.md")), Some(today));
        assert_eq!(updated(&dir.join("missing")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn claude_desktop_ne_recoit_plus_les_skills_par_memorypilot() {
        let home = std::env::temp_dir().join(format!("mcphub-catalog-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (agents, claude) = (home.join("agents"), home.join(".claude"));
        std::fs::create_dir_all(agents.join("skills/deploy")).unwrap();
        std::fs::write(
            agents.join("skills/deploy/SKILL.md"),
            "---\nname: deploy\n---\n",
        )
        .unwrap();
        let config = home.join("Library/Application Support/Claude");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("claude_desktop_config.json"),
            r#"{"mcpServers":{"MemoryPilot":{"command":"MemoryPilot"}}}"#,
        )
        .unwrap();
        let tools = ["claude".to_string()];
        let ctx = |beside_memorypilot| Ctx {
            home: &home,
            agents: &agents,
            claude: &claude,
            tools: &tools,
            beside_memorypilot,
        };

        // Dossier tenu par McpHub seul : MemoryPilot ne sert plus les skills à Claude Desktop.
        let alone = ctx(false);
        assert!(!alone.claude_app_reads_skills());
        let skills = alone.skills("skills", "perso", alone.claude_app_reads_skills());
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0]["targets"]["claude_app"], false);
        // Ancien emplacement : la valeur de MemoryPilot 4.19, qui écrit le même fichier.
        assert!(ctx(true).claude_app_reads_skills());
        // Avec le serveur McpHub dans sa config, Claude Desktop lit les skills par le hub ;
        // un plugin entier ne lui arrive pas pour autant.
        std::fs::write(
            config.join("claude_desktop_config.json"),
            r#"{"mcpServers":{"McpHub":{"command":"node"}}}"#,
        )
        .unwrap();
        assert!(alone.claude_app_reads_skills());
        assert!(!ctx(true).claude_app_reads_skills());
        std::fs::create_dir_all(agents.join("plugins/kit/.claude-plugin")).unwrap();
        std::fs::write(
            agents.join("plugins/kit/.claude-plugin/plugin.json"),
            r#"{"name":"kit"}"#,
        )
        .unwrap();
        let rendered: Value = serde_json::from_str(&alone.render()).unwrap();
        let target = |kind: &str| {
            rendered["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["type"] == kind)
                .map(|item| item["targets"]["claude_app"].clone())
        };
        assert_eq!(target("skill"), Some(json!(true)));
        assert_eq!(target("plugin"), Some(json!(false)));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn l_url_d_un_serveur_ne_garde_que_son_origine() {
        assert_eq!(
            server_origin("https://mcp.example.com/sse?key=secret").as_deref(),
            Some("https://mcp.example.com")
        );
        assert_eq!(
            server_origin("https://user:token@mcp.example.com:8443/t/abc#x").as_deref(),
            Some("https://mcp.example.com:8443")
        );
        assert_eq!(
            server_origin("http://127.0.0.1:3000").as_deref(),
            Some("http://127.0.0.1:3000")
        );
        assert_eq!(
            server_origin("https://a@b@host.example/p").as_deref(),
            Some("https://host.example")
        );
        assert_eq!(
            server_origin("HTTPS://[::1]:9000/mcp").as_deref(),
            Some("https://[::1]:9000")
        );
        assert_eq!(server_origin("https://token@/path"), None);
        assert_eq!(server_origin("mcp.example.com/sse"), None);
        assert_eq!(
            without_userinfo("https://x-access-token:ghp_abc@github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(
            without_userinfo("https://github.com/o/r@v1"),
            "https://github.com/o/r@v1"
        );
        assert_eq!(
            without_userinfo("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
    }
}
