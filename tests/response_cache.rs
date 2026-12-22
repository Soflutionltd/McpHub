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
        Self::configured(tag, |root| {
            let script = root.join("fake-server.sh");
            std::fs::write(&script, FAKE_SERVER).unwrap();
            json!({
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
            })
        })
    }

    fn configured(tag: &str, config: impl FnOnce(&std::path::Path) -> Value) -> Self {
        let root =
            std::env::temp_dir().join(format!("response-cache-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hub = root.join("hub");
        std::fs::create_dir_all(&hub).unwrap();
        let config = config(&root);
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

// The first reader cannot finish before the second starts. These rendezvous
// check overlap and ordering without comparing fragile wall-clock timings.
const SCRIPT_SERVER: &str = r##"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":%s}}\n' "$id" "$TOOLS" ;;
    *'"method":"tools/call"'*)
      label=$(printf '%s' "$line" | sed -n 's/.*"label":"\([a-z0-9]*\)".*/\1/p')
      printf 'start %s\n' "$label" >> "$ROOT/events"
      answer="$label"
      case "$label" in
        first)
          attempt=0
          while [ "$attempt" -lt 150 ]; do
            attempt=$((attempt + 1))
            test -f "$ROOT/second" && break
            sleep 0.02
          done
          test -f "$ROOT/second" || answer="sequential" ;;
        second) touch "$ROOT/second" ;;
        slow|middle) sleep 0.10 ;;
        longread|longwrite) sleep 1.4 ;;
        timeout) IFS= read -r ignored || exit 0 ;;
        fail)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"isError":true,"content":[{"type":"text","text":"read failed"}]}}\n' "$id"
          continue ;;
      esac
      printf 'end %s\n' "$label" >> "$ROOT/events"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$answer" ;;
  esac
done
"##;

fn script_hub(tag: &str, max_calls: usize) -> Hub {
    Hub::configured(tag, |root| {
        let path = root.join("script-server.sh");
        std::fs::write(&path, SCRIPT_SERVER).unwrap();
        let tools = [
            ("find_conversation", json!({"readOnlyHint":true})),
            ("get_unknown", json!({})),
            (
                "get_conflict",
                json!({"readOnlyHint":true,"destructiveHint":true}),
            ),
            (
                "get_once",
                json!({"readOnlyHint":true,"idempotentHint":false}),
            ),
            ("add_memory", json!({"readOnlyHint":false})),
            ("read_private", json!({"readOnlyHint":true})),
            ("read_confirm", json!({"readOnlyHint":true})),
        ]
        .map(|(name, annotations)| {
            json!({
                "name":name, "annotations":annotations, "description":"Local fixture",
                "inputSchema":{"type":"object","properties":{"label":{"type":"string"}}}
            })
        });
        let server = json!({
            "command":"/bin/sh", "args":[path],
            "env":{"PATH":"/usr/bin:/bin","ROOT":root,"TOOLS":json!(tools).to_string()}
        });
        let mut controller = server.clone();
        controller["controlsComputer"] = json!(true);
        let mut persistent = server.clone();
        persistent["idleTimeout"] = json!(false);
        json!({
            "servers":{"MemoryPilot":server,"other":server,"third":server,
                       "controller":controller,"persistent":persistent},
            "settings":{"preload":["MemoryPilot"],"codeMode":{"maxCalls":max_calls},
                "deferAfterSecs":if tag=="parallel-defer" {1} else {45},
                "permissions":{"confirmVia":"token","rules":[
                    {"server":"*","tool":"read_private","action":"deny"},
                    {"server":"*","tool":"read_confirm","action":"confirm"}
                ]}
            }
        })
    })
}

fn run_script(hub: &mut Hub, args: Value, failed: bool) -> Value {
    let reply = hub.request("tools/call", json!({"name":"mcphub_run","arguments":args}));
    assert_eq!(reply["result"]["isError"], failed, "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn script_parallel_reads_keep_ids_and_wait_for_writes() {
    let mut hub = script_hub("parallel", 10);
    let response = run_script(
        &mut hub,
        json!({"code":r#"
        return await Promise.all([
            mcp.call("MemoryPilot","find_conversation",{label:"first"}),
            mcp.call("other","find_conversation",{label:"second"}),
            mcp.call("third","add_memory",{label:"middle"}),
            mcp.call("MemoryPilot","find_conversation",{label:"last"})
        ]);
    "#}),
        false,
    );
    assert_eq!(
        response["result"],
        json!(["first", "second", "middle", "last"])
    );
    assert_eq!(response["calls"], 4);
    let log = std::fs::read_to_string(hub.root.join("events")).unwrap();
    let (reads, rest) = log.split_once("start middle\n").unwrap();
    assert!(
        reads.contains("end first\n") && reads.contains("end second\n"),
        "{log}"
    );
    assert_eq!(rest, "end middle\nstart last\nend last\n");
}

#[test]
fn script_ambiguous_reads_are_exclusive_in_both_directions() {
    let mut hub = script_hub("exclusive", 5);
    let exclusive = [
        ("other", "get_unknown"),
        ("other", "get_conflict"),
        ("other", "get_once"),
        ("other", "add_memory"),
        ("controller", "find_conversation"),
        ("persistent", "find_conversation"),
    ];
    for (server, tool) in exclusive {
        let response = run_script(
            &mut hub,
            json!({"code":format!(r#"
            return Promise.all([
                mcp.call("MemoryPilot","find_conversation",{{label:"slow"}}),
                mcp.call("{server}","{tool}",{{label:"middle"}}),
                mcp.call("third","find_conversation",{{label:"last"}})
            ]);
        "#)}),
            false,
        );
        assert_eq!(response["result"], json!(["slow", "middle", "last"]));
    }
    let log = std::fs::read_to_string(hub.root.join("events")).unwrap();
    assert_eq!(
        log,
        "start slow\nend slow\nstart middle\nend middle\nstart last\nend last\n"
            .repeat(exclusive.len())
    );
}

#[test]
fn script_parallel_calls_preserve_permissions_policy_quota_and_errors() {
    let mut hub = script_hub("parallel-limits", 7);
    let response = run_script(
        &mut hub,
        json!({
            "policy":{"denied_servers":["third"],"pinned_args":{"MemoryPilot":{"label":"slow"}}},
            "code":r#"
            const settled=await Promise.allSettled([
                mcp.call("MemoryPilot","find_conversation",{label:"slow"}),
                mcp.call("other","find_conversation",{label:"fail"}),
                mcp.call("other","read_private",{label:"denied"}),
                mcp.call("other","read_confirm",{label:"sensitive"}),
                mcp.call("memory-pilot","find_conversation",{label:"wrong"}),
                mcp.call("THIRD","find_conversation",{label:"blocked"}),
                mcp.call("other","find_conversation",{label:"last"}),
                mcp.call("other","find_conversation",{label:"over"})
            ]);
            return settled.map(r=>r.status==="fulfilled"?r.value:r.reason.message);
        "#
        }),
        false,
    );
    let values = response["result"].as_array().unwrap();
    assert_eq!(response["calls"], 8);
    assert_eq!(values[0], "slow");
    assert!(values[1].as_str().unwrap().contains("read failed"));
    assert!(values[3]
        .as_str()
        .unwrap()
        .contains("confirmation par jeton"));
    assert_eq!(values[6], "last");
    assert!(values[7].as_str().unwrap().contains("limite de 7"));
    let mut rows: Vec<_> = std::fs::read_to_string(hub.root.join("events"))
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("start ").map(str::to_owned))
        .collect();
    rows.sort();
    assert_eq!(rows, ["fail", "last", "slow"]);
}

#[test]
fn script_timeout_does_not_dispatch_a_waiting_write() {
    let mut hub = script_hub("parallel-timeout", 5);
    let response = run_script(
        &mut hub,
        json!({"timeout_secs":5,"code":r#"
        return Promise.all([
            mcp.call("MemoryPilot","find_conversation",{label:"timeout"}),
            mcp.call("other","add_memory",{label:"never"})
        ]);
    "#}),
        true,
    );
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("temps depasse"),
        "{response}"
    );
    assert_eq!(
        std::fs::read_to_string(hub.root.join("events")).unwrap(),
        "start timeout\n"
    );
}

#[test]
fn script_first_settled_promise_does_not_wait_for_a_late_read() {
    let mut hub = script_hub("parallel-race", 5);
    let response = run_script(
        &mut hub,
        json!({"timeout_secs":5,"code":r#"
        return Promise.race([
            mcp.call("MemoryPilot","find_conversation",{label:"timeout"}),
            mcp.call("other","find_conversation",{label:"fast"})
        ]);
    "#}),
        false,
    );
    assert_eq!(response["result"], "fast");
}

#[test]
fn script_deferred_handles_keep_reads_and_writes_ordered_until_completion() {
    let mut hub = script_hub("parallel-defer", 6);
    let response = run_script(
        &mut hub,
        json!({"timeout_secs":10,"code":r#"
        const replies = await Promise.all([
            mcp.call("MemoryPilot","find_conversation",{label:"longread"}),
            mcp.call("other","add_memory",{label:"longwrite"}),
            mcp.call("third","find_conversation",{label:"last"})
        ]);
        return replies.map(r=>r.status==="running" && r.handle ? "deferred" : r);
    "#}),
        false,
    );
    assert_eq!(response["result"], json!(["deferred", "deferred", "last"]));
    assert_eq!(
        std::fs::read_to_string(hub.root.join("events")).unwrap(),
        "start longread\nend longread\nstart longwrite\nend longwrite\nstart last\nend last\n"
    );
}
