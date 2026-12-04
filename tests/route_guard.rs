//! Garde d'aiguillage, de bout en bout : le vrai binaire lancé comme Claude Code lance un hook
//! (`McpHub hook pre-tool-use`, JSON sur stdin). Config et dossiers temporaires : jamais
//! ~/.McpHub ni ~/.claude.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Home {
    root: PathBuf,
}

impl Home {
    fn new(tag: &str, config: &Value) -> Self {
        let root =
            std::env::temp_dir().join(format!("route-guard-e2e-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("hub")).unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("hub").join("config.json"), config.to_string()).unwrap();
        Self { root }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_McpHub"));
        command
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.join("user-home"))
            .env("MCPHUB_HOME", self.root.join("hub"))
            .env(
                "MCPHUB_PROJECTS",
                self.root.join("hub").join("projects.json"),
            );
        command
    }

    /// Lance le hook avec `input` : (code, stdout, stderr).
    fn hook(&self, input: &str, extra_env: &[(&str, &str)]) -> (i32, String, String) {
        let mut command = self.command(&["hook", "pre-tool-use"]);
        for (k, v) in extra_env {
            command.env(k, v);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("McpHub hook");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn bash(&self, command: &str) -> (i32, String, String) {
        let input = json!({
            "session_id": "s",
            "cwd": self.root.join("work"),
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": command, "description": "d" },
            "tool_use_id": "t"
        });
        self.hook(&input.to_string(), &[])
    }

    fn work(&self) -> &Path {
        &self.root
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Config d'un utilisateur réaliste : 25 serveurs dont la moitié déclarent des règles, et des
/// serveurs connus qui n'en déclarent aucune (règles par défaut).
fn config() -> Value {
    let mut servers = serde_json::Map::new();
    for i in 0..25 {
        let mut entry = json!({ "command": "x", "intent": format!("server {}", i) });
        if i % 2 == 0 {
            entry["routes"] = json!([
                { "tool": "Bash", "match": format!("tool{}\\s+(run|deploy)", i), "use": "run" },
                { "tool": "WebFetch", "match": format!("^https://site{}\\.example", i) }
            ]);
        }
        servers.insert(format!("server-{}", i), entry);
    }
    servers.insert(
        "cf-orchestrator".into(),
        json!({ "command": "x", "routes": [
            { "tool": "Bash", "match": "wrangler\\s+(deploy|pages)", "use": "deploy", "why": "Deploys are isolated per project." }
        ]}),
    );
    for (name, entry) in [
        (
            "deps",
            json!({ "command": "npx", "args": ["-y", "depsonar@2.1.0"] }),
        ),
        (
            "browser",
            json!({ "command": "node", "args": ["/opt/rocketwright/dist/cli.js"] }),
        ),
        ("db", json!({ "url": "https://mcp.supabase.com/mcp" })),
        ("pdf", json!({ "command": "alto-mcp" })),
        (
            "audit",
            json!({ "command": "npx", "args": ["chrome-devtools-mcp@latest"] }),
        ),
        ("phone", json!({ "command": "phonesimulator" })),
    ] {
        servers.insert(name.into(), entry);
    }
    servers.insert(
        "off".into(),
        json!({ "command": "x", "disabled": true, "routes": [{ "tool": "Bash", "match": "git" }] }),
    );
    json!({ "mcpServers": servers })
}

#[test]
fn refus_au_format_de_claude_code() {
    let home = Home::new("refus", &config());
    let (code, out, err) = home.bash("cd site && npx wrangler deploy");
    assert_eq!(code, 0, "{}", err);
    let output: Value = serde_json::from_str(out.trim()).expect("JSON de refus");
    assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason = output["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(
        reason.starts_with("[McpHub route] Use the McpHub server cf-orchestrator for this: mcphub_call {\"server\":\"cf-orchestrator\",\"tool\":\"deploy\"}."),
        "{}",
        reason
    );
    assert!(reason.ends_with("If that server returned an error, report the error to the user and fix it; do not work around it with another tool."));

    // Rien à aiguiller : aucune sortie.
    for command in [
        "git commit -m \"wrangler deploy\"",
        "which wrangler",
        "ls -la",
        "git status",
    ] {
        let (code, out, _) = home.bash(command);
        assert_eq!((code, out.as_str()), (0, ""), "{}", command);
    }
    // Coupée par l'utilisateur.
    let input = json!({ "tool_name": "Bash", "tool_input": { "command": "wrangler deploy" }, "cwd": home.work() });
    let (code, out, _) = home.hook(&input.to_string(), &[("MCPHUB_ROUTE_GUARD", "0")]);
    assert_eq!((code, out.as_str()), (0, ""));
}

#[test]
fn une_erreur_ne_bloque_jamais_l_agent() {
    let home = Home::new("erreur", &config());
    let (code, out, err) = home.hook("{ not json", &[]);
    assert_eq!((code, out.as_str()), (0, ""));
    assert_eq!(err.lines().count(), 1, "{}", err);

    // Config invalide (expression fausse) : rien n'est refusé, une ligne sur stderr.
    std::fs::write(
        home.root.join("hub").join("config.json"),
        json!({ "mcpServers": { "cf": { "command": "x", "routes": [{ "tool": "Bash", "match": "(" }] } } })
            .to_string(),
    )
    .unwrap();
    let (code, out, err) = home.bash("wrangler deploy");
    assert_eq!((code, out.as_str()), (0, ""));
    assert!(err.contains("cf : routes[0].match"), "{}", err);
    // `hook status` le dit, avec le nom du serveur.
    let status = home.command(&["hook", "status"]).output().unwrap();
    assert_eq!(status.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&status.stderr).contains("cf : routes[0].match"));
}

#[test]
fn installation_par_la_ligne_de_commande() {
    let home = Home::new("install", &config());
    let settings = home.root.join("settings.json");
    std::fs::write(&settings, r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"lint"}]}]}}"#).unwrap();
    let run = |args: &[&str]| {
        let out = home
            .command(args)
            .arg("--settings")
            .arg(&settings)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{:?}", out);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(run(&["hook", "install", "--global"]).starts_with("Route guard installed"));
    assert!(run(&["hook", "install"]).starts_with("Route guard already installed"));
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    let pre = written["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 2);
    let ours = &pre[1];
    assert!(ours["matcher"]
        .as_str()
        .unwrap()
        .contains("mcp__McpHub__mcphub_call"));
    let command = ours["hooks"][0]["command"].as_str().unwrap();
    assert!(command.ends_with(" hook pre-tool-use"), "{}", command);
    assert_eq!(ours["hooks"][0]["timeout"], 5);
    let status = run(&["hook", "status"]);
    assert!(status.contains("installed in"), "{}", status);
    assert!(status.contains("cf-orchestrator <- Bash"), "{}", status);
    assert!(!status.contains("off <-"), "{}", status);
    assert!(run(&["hook", "uninstall"]).starts_with("Route guard removed"));
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"lint"}]}]}})
    );
}

#[test]
fn regles_par_defaut_de_bout_en_bout() {
    let home = Home::new("defauts", &config());
    let (code, out, err) = home.bash("cd app && npm outdated --json");
    assert_eq!(code, 0, "{}", err);
    let output: Value = serde_json::from_str(out.trim()).expect("JSON de refus");
    let reason = output["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(
        reason.starts_with("[McpHub route] Use the McpHub server deps for this: mcphub_call {\"server\":\"deps\",\"tool\":\"depsonar_check\"}."),
        "{}",
        reason
    );
    let status = home.command(&["hook", "status"]).output().unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.contains("deps <- Bash /^(npm|pnpm|yarn|bun)"),
        "{}",
        status
    );
    assert!(status.contains("[default: depsonar]"), "{}", status);
    assert!(
        status.contains("cf-orchestrator <- Bash /wrangler"),
        "{}",
        status
    );
    assert!(status.contains("[config]"), "{}", status);
    // Coupées dans les réglages : plus de refus, et `hook status` le dit.
    let mut off = config();
    off["settings"] = json!({ "routeGuard": { "defaults": false } });
    std::fs::write(home.root.join("hub").join("config.json"), off.to_string()).unwrap();
    let (code, out, _) = home.bash("npm outdated");
    assert_eq!((code, out.as_str()), (0, ""));
    let status = home.command(&["hook", "status"]).output().unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains("default rules turned off"), "{}", status);
    assert!(!status.contains("[default:"), "{}", status);
}

/// Latence du hook, processus compris (ce que Claude Code attend avant chaque outil).
#[test]
fn le_hook_repond_bien_sous_50_ms() {
    let home = Home::new("latence", &config());
    // Premier lancement : cache disque du binaire chaud.
    home.bash("wrangler deploy");
    let mut samples: Vec<Duration> = Vec::new();
    for i in 0..30 {
        let command = match i % 3 {
            0 => "cd site && npx wrangler deploy",
            1 => "cd app && npm outdated",
            _ => "ls -la && git status",
        };
        let start = Instant::now();
        let (code, _, _) = home.bash(command);
        samples.push(start.elapsed());
        assert_eq!(code, 0);
    }
    samples.sort();
    let median = samples[samples.len() / 2];
    let p90 = samples[samples.len() * 9 / 10];
    eprintln!(
        "route guard latency over {} runs: median {:.1} ms, p90 {:.1} ms, max {:.1} ms",
        samples.len(),
        median.as_secs_f64() * 1000.0,
        p90.as_secs_f64() * 1000.0,
        samples.last().unwrap().as_secs_f64() * 1000.0
    );
    assert!(median < Duration::from_millis(50), "median {:?}", median);
}
