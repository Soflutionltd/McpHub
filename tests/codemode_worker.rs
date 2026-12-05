//! End-to-end tests for the isolated `McpHub _codemode` subprocess (embedded QuickJS-NG,
//! zero Node.js dependency, runs with cleared environment).

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde_json::{json, Value};

fn spawn_worker() -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_McpHub"))
        .arg("_codemode")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn McpHub _codemode")
}

#[test]
fn codemode_subprocess_executes_js_and_roundtrips_mcp_calls_without_node() {
    let start_time = Instant::now();
    let mut child = spawn_worker();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let start = json!({
        "t": "start",
        "timeout_secs": 10,
        "code": r#"
            console.log("boot");
            const [x, y] = await Promise.all([
                mcp.call("srv", "double", { n: 21 }),
                mcp.search("sql", "supabase"),
            ]);
            return { x, y, noNode: typeof process === "undefined" };
        "#
    });
    writeln!(stdin, "{}", start).unwrap();
    stdin.flush().unwrap();

    // Expect 2 concurrent requests (`call` and `search`), reply to each.
    for _ in 0..2 {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let req: Value = serde_json::from_str(line.trim()).expect("request JSON");
        let id = req["id"].as_u64().unwrap();
        let reply = match req["t"].as_str() {
            Some("call") => {
                let n = req["args"]["n"].as_i64().unwrap();
                json!({ "id": id, "ok": true, "result": n * 2 })
            }
            Some("search") => json!({ "id": id, "ok": true, "result": ["execute_sql"] }),
            other => panic!("unexpected request kind: {:?}", other),
        };
        writeln!(stdin, "{}", reply).unwrap();
        stdin.flush().unwrap();
    }

    let mut done_line = String::new();
    stdout.read_line(&mut done_line).unwrap();
    let done: Value = serde_json::from_str(done_line.trim()).expect("done JSON");
    assert_eq!(done["t"], "done", "{}", done_line);
    assert_eq!(
        done["result"],
        json!({ "x": 42, "y": ["execute_sql"], "noNode": true })
    );
    assert_eq!(done["logs"], json!(["boot"]));

    let status = child.wait().unwrap();
    assert!(status.success(), "worker exited with {}", status);
    eprintln!(
        "codemode subprocess roundtrip completed in {:.1} ms",
        start_time.elapsed().as_secs_f64() * 1000.0
    );
}

#[test]
fn codemode_subprocess_interrupts_infinite_loop() {
    let mut child = spawn_worker();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let start = json!({
        "t": "start",
        "timeout_secs": 1,
        "code": "while (true) {}"
    });
    writeln!(stdin, "{}", start).unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let msg: Value = serde_json::from_str(line.trim()).expect("error JSON");
    assert_eq!(msg["t"], "error", "{}", line);
    assert!(
        msg["message"]
            .as_str()
            .unwrap_or_default()
            .contains("temps depasse"),
        "{}",
        line
    );
    let status = child.wait().unwrap();
    assert!(status.success(), "worker exited with {}", status);
}
