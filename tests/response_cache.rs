//! Cache des réponses, de bout en bout : le vrai binaire (`McpHub stdio`) et un faux serveur MCP
//! dont chaque appel renvoie un numéro nouveau. Une réponse identique à la précédente vient donc
//! du cache. Config et dossiers temporaires : jamais ~/.McpHub.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

/// Trois outils de lecture (par le nom ou par `readOnlyHint`) : chaque appel renvoie le numéro
/// suivant, tenu dans un fichier.
const FAKE_SERVER: &str = r##"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"get_page","description":"Page","inputSchema":{"type":"object"}},{"name":"get_status","description":"Status","inputSchema":{"type":"object"}},{"name":"lookup","description":"Lookup","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      count=$(($(cat "$COUNT_FILE" 2>/dev/null || echo 0) + 1))
      echo "$count" > "$COUNT_FILE"
      case "$line" in
        *'"scenario":"blocked"'*|*'"scenario":"refused"'*|*'"scenario":"cut"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"isError":true,"content":[{"type":"text","text":"#1 FAILED: check the effect before resuming"}]}}\n' "$id"
          continue ;;
        *'"scenario":"literal"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"page says FAILED"}]}}\n' "$id"
          continue ;;
      esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"call %s"}]}}\n' "$id" "$count" ;;
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"##;

struct Hub {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    root: PathBuf,
    next_id: u64,
}

impl Hub {
    fn start(tag: &str, response_cache: Value) -> Self {
        let root =
            std::env::temp_dir().join(format!("response-cache-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hub = root.join("hub");
        std::fs::create_dir_all(&hub).unwrap();
        let script = root.join("fake-server.sh");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let config = json!({
            "servers": {
                "docs": {
                    "command": "/bin/sh",
                    "args": [script.to_string_lossy()],
                    "env": {
                        "PATH": "/usr/bin:/bin",
                        "COUNT_FILE": root.join("count").to_string_lossy()
                    },
                    "sandbox": false
                }
            },
            "settings": { "preload": "none", "responseCache": response_cache }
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
        hub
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

    /// `mcphub_call` : le texte renvoyé, et si la réponse est annoncée comme venant du cache.
    fn call(&mut self, tool: &str, bypass_cache: bool) -> (String, bool) {
        let resp = self.request(
            "tools/call",
            json!({
                "name": "mcphub_call",
                "arguments": {
                    "server": "docs", "tool": tool, "arguments": {}, "bypass_cache": bypass_cache
                }
            }),
        );
        assert!(resp.get("error").is_none(), "{}", resp);
        let result = &resp["result"];
        (
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            result["_cache"]["hit"] == json!(true),
        )
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn tool_failures_are_never_replayed_or_cached_in_direct_and_script_calls() {
    let mut hub = Hub::start("effects", json!({ "tools": ["docs__get_page"] }));
    let mut expected = 0;
    for scenario in ["blocked", "refused", "cut", "literal"] {
        let failed = scenario != "literal";
        for _ in 0..2 {
            let response = hub.request(
                "tools/call",
                json!({"name":"mcphub_call", "arguments":{
                    "server":"docs", "tool":"get_page","arguments":{"scenario":scenario}
                }}),
            );
            assert_eq!(response["result"]["isError"] == true, failed, "{response}");
            assert!(response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("FAILED"));
            if failed || response["result"]["_cache"]["hit"] != true {
                expected += 1;
            }
            assert_eq!(
                std::fs::read_to_string(hub.root.join("count"))
                    .unwrap()
                    .trim(),
                expected.to_string()
            );
        }
        let code = format!("try {{await mcp.call('docs','get_status',{{scenario:'{scenario}'}});return 'completed';}}catch(e){{return 'caught';}}");
        let response = hub.request(
            "tools/call",
            json!({"name":"mcphub_run","arguments":{"code":code}}),
        );
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains(if failed { "caught" } else { "completed" }),
            "{response}"
        );
        expected += 1;
        assert_eq!(
            std::fs::read_to_string(hub.root.join("count"))
                .unwrap()
                .trim(),
            expected.to_string()
        );
    }
}

#[test]
fn script_scope_survives_detached_calls_and_omits_private_source() {
    let mut hub = Hub::start("trace", json!({}));
    let response=hub.request("tools/call",json!({"name":"mcphub_run","arguments":{
   "_mcphub_context":{"session":"private-session","cwd":hub.root},
   "code":"// private-script-marker\ntry { await mcp.call('docs','get_status',{scenario:'cut'}); } catch { return 7; }"
 }}));
    assert_ne!(response["result"]["isError"], true, "{response}");
    let path = hub.root.join("hub").join("audit.jsonl");
    for _ in 0..100 {
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(!content.contains("private-session") && !content.contains("private-script-marker"));
        let rows: Vec<Value> = content
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        if let (Some(parent), Some(child)) = (
            rows.iter().find(|r| r["tool"] == "mcphub_run"),
            rows.iter().find(|r| r["tool"] == "get_status"),
        ) {
            assert_eq!(child["status"], "tool_error");
            assert_eq!(parent["status"], "ok");
            assert!(parent["trace"]["session"].is_string());
            assert_eq!(child["trace"]["session"], parent["trace"]["session"]);
            assert_eq!(child["trace"]["parent_id"], parent["trace"]["call_id"]);
            assert_eq!(child["trace"]["step"], 0);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("missing scoped audit rows");
}

#[test]
fn seul_l_outil_designe_est_servi_par_le_cache() {
    let mut hub = Hub::start("liste", json!({ "tools": ["docs__get_page"] }));

    // Désigné : la deuxième réponse est celle de la première, et elle le dit.
    assert_eq!(hub.call("get_page", false), ("call 1".into(), false));
    assert_eq!(hub.call("get_page", false), ("call 1".into(), true));

    // Lecture par le nom, non désignée : jamais servie par le cache.
    assert_eq!(hub.call("get_status", false), ("call 2".into(), false));
    assert_eq!(hub.call("get_status", false), ("call 3".into(), false));
    // Cette lecture n'a pas vidé le cache du serveur ; bypass_cache force un appel réel.
    assert_eq!(hub.call("get_page", false), ("call 1".into(), true));
    assert_eq!(hub.call("get_page", true), ("call 4".into(), false));

    // Lecture par readOnlyHint: true, non désignée : pas davantage servie par le cache.
    assert_eq!(hub.call("lookup", false), ("call 5".into(), false));
    assert_eq!(hub.call("lookup", false), ("call 6".into(), false));
}

#[test]
fn un_appel_qui_saute_le_cache_y_range_la_reponse_fraiche() {
    let mut hub = Hub::start("frais", json!({ "tools": ["docs__get_page"] }));
    assert_eq!(hub.call("get_page", false), ("call 1".into(), false));
    assert_eq!(hub.call("get_page", true), ("call 2".into(), false));
    // L'appel suivant sert la réponse fraîche, pas celle d'avant.
    assert_eq!(hub.call("get_page", false), ("call 2".into(), true));
}

#[test]
fn sans_liste_rien_n_est_servi_par_le_cache() {
    let mut hub = Hub::start("vide", json!({}));
    assert_eq!(hub.call("get_page", false), ("call 1".into(), false));
    assert_eq!(hub.call("get_page", false), ("call 2".into(), false));
    assert_eq!(hub.call("lookup", false), ("call 3".into(), false));
    assert_eq!(hub.call("lookup", false), ("call 4".into(), false));
}
