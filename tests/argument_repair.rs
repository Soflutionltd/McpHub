//! Arguments inconnus, de bout en bout : le vrai binaire (`McpHub stdio`) et un faux serveur MCP.
//! Un nom sans ambiguïté est renommé sur un outil en lecture seule, refusé partout ailleurs.
//! Config et dossiers temporaires : jamais ~/.McpHub.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

/// `audit` (lecture seule, `project`), `scan` (lecture seule, `directory` et `project`),
/// `deploy` (écriture, `project`) et `lint` (lecture seule, `project` ; `path` en plus une fois
/// le fichier `updated` présent, comme un serveur mis à jour sans changement de config). Chaque
/// appel reçu est noté dans `calls`.
const FAKE_SERVER: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      lint='"project":{"type":"string"}'
      if [ -f "$FAKE_DIR/updated" ]; then lint='"project":{"type":"string"},"path":{"type":"string"}'; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"audit","description":"Audit","inputSchema":{"type":"object","properties":{"project":{"type":"string"}}},"annotations":{"readOnlyHint":true}},{"name":"scan","description":"Scan","inputSchema":{"type":"object","properties":{"directory":{"type":"string"},"project":{"type":"string"}}},"annotations":{"readOnlyHint":true}},{"name":"deploy","description":"Deploy","inputSchema":{"type":"object","properties":{"project":{"type":"string"}}}},{"name":"lint","description":"Lint","inputSchema":{"type":"object","properties":{%s}},"annotations":{"readOnlyHint":true}}]}}\n' "$id" "$lint" ;;
    *'"method":"tools/call"'*)
      echo "$line" >> "$FAKE_DIR/calls"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"done"}]}}\n' "$id" ;;
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;

struct Hub {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root: PathBuf,
    next_id: u64,
}

impl Hub {
    fn start(tag: &str, settings: Value) -> Self {
        let root =
            std::env::temp_dir().join(format!("argument-repair-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hub = root.join("hub");
        std::fs::create_dir_all(&hub).unwrap();
        let script = root.join("fake-server.sh");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let mut settings = settings;
        settings["preload"] = json!("none");
        let config = json!({
            "servers": {
                "deps": {
                    "command": "/bin/sh",
                    "args": [script.to_string_lossy()],
                    "env": {
                        "PATH": "/usr/bin:/bin",
                        "FAKE_DIR": root.to_string_lossy()
                    },
                    "sandbox": false
                }
            },
            "settings": settings
        });
        std::fs::write(hub.join("config.json"), config.to_string()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_McpHub"))
            .arg("stdio")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.join("user-home"))
            .env("MCPHUB_HOME", &hub)
            .env("MCPHUB_VAULT_BACKEND", "file")
            .env("MCPHUB_PROJECTS", hub.join("projects.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if std::env::var("MCPHUB_TEST_STDERR").is_ok() {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .spawn()
            .expect("McpHub stdio");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut hub = Self {
            child,
            stdin,
            stdout,
            root,
            next_id: 1,
        };
        hub.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
        );
        hub.wait_for_catalog();
        hub
    }

    /// Le contrôle des arguments lit le catalogue : attendre que le faux serveur y soit.
    fn wait_for_catalog(&mut self) {
        for _ in 0..100 {
            let found = self.request(
                "tools/call",
                json!({ "name": "mcphub_search", "arguments": { "query": "audit lint deploy" } }),
            );
            if found.to_string().contains("lint") {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("catalogue jamais construit");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{}", line).unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut buf = String::new();
            assert!(
                self.stdout.read_line(&mut buf).unwrap() > 0,
                "McpHub s'est arrete"
            );
            let Ok(msg) = serde_json::from_str::<Value>(&buf) else {
                continue;
            };
            if msg.get("id") == Some(&json!(id)) {
                return msg;
            }
        }
    }

    /// `mcphub_call` sur le faux serveur : la réponse JSON-RPC entière.
    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({
                "name": "mcphub_call",
                "arguments": { "server": "deps", "tool": tool, "arguments": arguments }
            }),
        )
    }

    /// Appels reçus par le faux serveur.
    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("calls"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Lignes du journal d'audit.
    fn audit(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("hub").join("audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn error_message(response: &Value) -> String {
    response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("refus attendu : {}", response))
        .to_string()
}

#[test]
fn argument_sans_ambiguite_renomme_seulement_sur_un_outil_en_lecture_seule() {
    let mut hub = Hub::start("renomme", json!({}));

    // Lecture seule, un seul candidat : renommé, exécuté, et l'agent en est averti.
    let response = hub.call("audit", json!({ "path": "/srv/app" }));
    assert!(response.get("error").is_none(), "{}", response);
    let result = &response["result"];
    assert_eq!(
        result["content"][0]["text"],
        "Note: argument 'path' was read as 'project'. Use the declared name next time."
    );
    assert_eq!(result["content"][1]["text"], "done");
    let calls = hub.calls();
    assert_eq!(calls.len(), 1, "{:?}", calls);
    assert_eq!(
        calls[0]["params"]["arguments"],
        json!({ "project": "/srv/app" })
    );
    // Audit exact : appel réussi, renommage noté par les noms seuls.
    // Écrit en tâche de fond : attendu un instant.
    let line = (0..50)
        .find_map(|_| {
            let found = hub
                .audit()
                .into_iter()
                .find(|l| l["tool"] == "audit" && l["status"] != "blocked");
            if found.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            found
        })
        .unwrap_or_else(|| panic!("ligne d'audit absente : {:?}", hub.audit()));
    assert_eq!(line["status"], "ok", "{}", line);
    assert_eq!(line["renamed_arguments"], json!(["path->project"]));

    // Outil qui écrit : refusé, rien n'est exécuté.
    let message = error_message(&hub.call("deploy", json!({ "path": "/srv/app" })));
    assert!(
        message.contains("Did you mean 'project' for 'path'?"),
        "{}",
        message
    );

    // Ambigu : refusé, les deux candidats nommés.
    let message = error_message(&hub.call("scan", json!({ "path": "/srv/app" })));
    assert!(
        message.contains("Did you mean 'directory' or 'project' for 'path'?"),
        "{}",
        message
    );

    // Candidat déjà fourni : refusé (deux valeurs pour un même argument).
    let message = error_message(&hub.call("audit", json!({ "path": "/a", "project": "/b" })));
    assert!(message.contains("Unknown argument 'path'"), "{}", message);

    assert_eq!(hub.calls().len(), 1, "seul le premier appel est parti");
}

#[test]
fn serveur_mis_a_jour_relu_avant_de_refuser_un_argument() {
    let mut hub = Hub::start("relu", json!({ "toolSecurity": { "pinning": "off" } }));
    // Le serveur tourne avec son premier schéma.
    let first = hub.call("lint", json!({ "project": "/a" }));
    assert!(first.get("error").is_none(), "{}", first);
    // Nouvelle version : `path` accepté, sans changement de config.
    std::fs::write(hub.root.join("updated"), "").unwrap();
    let response = hub.call("lint", json!({ "path": "/b" }));
    assert!(response.get("error").is_none(), "{}", response);
    assert_eq!(response["result"]["content"][0]["text"], "done");
    assert!(response["result"].get("_arguments_renamed").is_none());
    assert_eq!(
        hub.calls().last().unwrap()["params"]["arguments"],
        json!({ "path": "/b" })
    );
}

#[test]
fn schema_relu_reste_soumis_a_l_epinglage() {
    // Épinglage par défaut (block) : la définition changée part en quarantaine, jamais exécutée.
    let mut hub = Hub::start("epingle", json!({}));
    let first = hub.call("lint", json!({ "project": "/a" }));
    assert!(first.get("error").is_none(), "{}", first);
    std::fs::write(hub.root.join("updated"), "").unwrap();
    let message = error_message(&hub.call("lint", json!({ "path": "/b" })));
    assert!(message.contains("Bloque par McpHub"), "{}", message);
    assert_eq!(hub.calls().len(), 1, "rien d'autre n'est parti");
}

#[test]
fn discovery_remembers_only_successful_tool_names_without_replaying() {
    let mut hub = Hub::start("recall", json!({}));
    let catalog = |hub: &mut Hub| hub.request("tools/list", json!({})).to_string();
    assert!(!catalog(&mut hub).contains("deps.audit("));
    assert!(hub
        .call("deploy", json!({"path":"private-value"}))
        .get("error")
        .is_some());
    assert!(hub
        .call("audit", json!({"project":"private-value"}))
        .get("error")
        .is_none());
    let tools = hub.request("tools/list", json!({}));
    let description = |name: &str| {
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()["description"]
            .as_str()
            .unwrap()
    };
    assert!(description("mcphub_search").starts_with("Skip search"));
    assert!(description("mcphub_call").starts_with("Known here"));
    assert!(description("mcphub_call").contains("skip mcphub_search"));
    let hints = tools.to_string();
    assert!(hints.contains("deps.audit("));
    assert!(!hints.contains("deps.deploy("));
    assert!(!hints.contains("private-value"));
    let saved = std::fs::read_to_string(hub.root.join("hub/tool-recall.json")).unwrap();
    assert!(!saved.contains("private-value"));
    assert!(!saved.contains("deploy"));
    assert_eq!(hub.calls().len(), 1);
}
