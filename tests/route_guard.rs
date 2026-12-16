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

/// Config d'un utilisateur réaliste : 25 serveurs dont la moitié déclarent des règles.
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

/// Latence du hook, processus compris (ce que Claude Code attend avant chaque outil).
#[test]
fn le_hook_repond_bien_sous_50_ms() {
    let home = Home::new("latence", &config());
    // Premier lancement : cache disque du binaire chaud.
    home.bash("wrangler deploy");
    let mut samples: Vec<Duration> = Vec::new();
    for i in 0..30 {
        let command = if i % 2 == 0 {
            "cd site && npx wrangler deploy"
        } else {
            "ls -la && git status"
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

/// Décision du hook pour une ligne Bash : "deny", "ask", ou "" quand l'appel passe.
fn decision(home: &Home, command: &str) -> String {
    let (code, out, err) = home.bash(command);
    assert_eq!(code, 0, "{}", err);
    if out.trim().is_empty() {
        return String::new();
    }
    let output: Value = serde_json::from_str(out.trim()).expect("JSON du hook");
    output["hookSpecificOutput"]["permissionDecision"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn with_modes(global: Option<&str>, rule: Option<&str>) -> Value {
    let mut config = json!({ "mcpServers": {
        "phonesimulator": { "command": "x", "routes": [
            { "tool": "Bash", "match": "^xcrun\\s+simctl\\b", "use": "screenshot" }
        ]},
        "cf-orchestrator": { "command": "x", "routes": [
            { "tool": "Bash", "match": "wrangler\\s+deploy", "use": "deploy" }
        ]}
    }});
    if let Some(mode) = rule {
        config["mcpServers"]["phonesimulator"]["routes"][0]["mode"] = json!(mode);
    }
    if let Some(mode) = global {
        config["settings"] = json!({ "routeGuard": { "mode": mode } });
    }
    config
}

#[test]
fn sans_mode_ecrit_le_comportement_reste_auto() {
    let home = Home::new("mode-defaut", &with_modes(None, None));
    assert_eq!(
        decision(&home, "xcrun simctl io booted screenshot x.png"),
        "deny"
    );
    assert_eq!(decision(&home, "wrangler deploy"), "deny");
    // Le refus donne l'identifiant du garde-fou et dit que seul l'utilisateur peut l'abaisser.
    let (_, out, _) = home.bash("xcrun simctl pbpaste booted");
    assert!(
        out.contains("only they can lower this guardrail"),
        "{}",
        out
    );
}

#[test]
fn mode_ask_passe_la_main_a_l_utilisateur() {
    let home = Home::new("mode-ask", &with_modes(None, Some("ask")));
    let (code, out, _) = home.bash("xcrun simctl pbpaste booted");
    assert_eq!(code, 0);
    let output: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "ask");
    let reason = output["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(reason.starts_with("[McpHub guardrail]"), "{}", reason);
    assert!(reason.contains("phonesimulator"), "{}", reason);
    // L'autre règle garde son mode (Auto par défaut).
    assert_eq!(decision(&home, "wrangler deploy"), "deny");
}

#[test]
fn mode_off_laisse_passer() {
    let home = Home::new("mode-off", &with_modes(None, Some("off")));
    assert_eq!(decision(&home, "xcrun simctl pbpaste booted"), "");
    assert_eq!(decision(&home, "wrangler deploy"), "deny");
}

#[test]
fn le_mode_global_s_applique_sauf_a_une_regle_qui_a_le_sien() {
    let home = Home::new("mode-global", &with_modes(Some("off"), Some("auto")));
    assert_eq!(decision(&home, "xcrun simctl pbpaste booted"), "deny");
    assert_eq!(decision(&home, "wrangler deploy"), "");
    let home = Home::new("mode-global-ask", &with_modes(Some("ask"), None));
    assert_eq!(decision(&home, "xcrun simctl pbpaste booted"), "ask");
    assert_eq!(decision(&home, "wrangler deploy"), "ask");
}

#[test]
fn la_regle_la_plus_stricte_l_emporte() {
    // Deux règles nomment la même ligne : l'une coupée, l'autre en Auto.
    let mut config = with_modes(None, Some("off"));
    config["mcpServers"]["cf-orchestrator"]["routes"][0]["match"] = json!("xcrun");
    let home = Home::new("mode-plus-strict", &config);
    assert_eq!(decision(&home, "xcrun simctl pbpaste booted"), "deny");
}

#[test]
fn mode_invalide_jamais_bloquant_et_signale() {
    let home = Home::new("mode-invalide", &with_modes(None, Some("maybe")));
    let (code, out, err) = home.bash("xcrun simctl pbpaste booted");
    assert_eq!((code, out.as_str()), (0, ""));
    assert!(err.contains("routes[0].mode"), "{}", err);
    let home = Home::new("mode-global-invalide", &with_modes(Some("maybe"), None));
    let (code, out, err) = home.bash("wrangler deploy");
    assert_eq!((code, out.as_str()), (0, ""));
    assert!(err.contains("settings.routeGuard.mode"), "{}", err);
}

#[test]
fn le_statut_montre_le_mode_de_chaque_regle() {
    let mut config = with_modes(Some("ask"), Some("off"));
    config["settings"]["routeGuard"]["engine"] = json!(false);
    let home = Home::new("mode-statut", &config);
    let settings = home.root.join("settings.json");
    let out = home
        .command(&["hook", "status", "--settings"])
        .arg(&settings)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("Guardrails: ask by default, automatic second pass off"),
        "{}",
        text
    );
    assert!(text.contains("[off] phonesimulator <- Bash"), "{}", text);
    assert!(text.contains("[ask] cf-orchestrator <- Bash"), "{}", text);
}
