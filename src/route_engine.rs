//! The route guard's second pass, for a call no route rule names.
//!
//! The route dictionary reads what the call is trying to do ("iOS simulator screenshot",
//! "Stripe"), the running McpHub's own search says which connected server does that job, and
//! the guard acts on how sure that answer is:
//!
//! - sure, on a need the dictionary lets it refuse: the call is refused once per session and
//!   need, naming the server; the same call made again goes through;
//! - likely: the call goes through, with a note naming the server, once per session and need.
//!
//! No server is named here: the answer comes from whatever the hub serves. When the hub is not
//! running, does not answer in time or knows no server for the need, the call goes through.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::route_dictionary::{Need, Reach};
use crate::route_guard::{Visibility, DENY_MARKER};
use crate::search::ServerHit;

/// A server is sure only when its best tool holds every word of the need.
const SURE_COVERAGE: f64 = 1.0;
/// Any other server within this share of the best one's relevance must hold every word too:
/// otherwise the need's words are common ones and the answer is a guess.
const CLEAR_LEAD: f64 = 0.7;
/// A note needs more than half of the need's words: one word of two ("outdated", "PDF") is
/// found in too many tools that do something else.
const LIKELY_COVERAGE: f64 = 0.6;
/// How long the hook waits for the hub: well inside Claude Code's hook timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const READ_TIMEOUT: Duration = Duration::from_millis(1500);
/// Largest answer read from the hub.
const MAX_REPLY_BYTES: u64 = 256 * 1024;
/// Notes already given are forgotten after a day.
const NOTE_LIFETIME_SECS: u64 = 24 * 60 * 60;
const NOTES_FILE: &str = "route-notes.json";

/// What the guard does with a call.
#[derive(Debug, PartialEq)]
pub enum Advice {
    /// Refuse the call with this reason.
    Refuse(String),
    /// Put the call to the user, with this reason (a rule set to Ask).
    Ask(String),
    /// Let the call through with this note for the agent.
    Note(String),
}

/// How sure the hub's answer to a need is.
#[derive(Debug, PartialEq)]
enum Verdict<'a> {
    /// Every server close to the best one does the whole job: the best first.
    Sure(Vec<&'a ServerHit>),
    /// The best server holds most of the need's words.
    Likely(&'a ServerHit),
    Unknown,
}

/// The need a built-in call carries, if the dictionary knows it.
pub fn need_of(tool: &str, tool_input: &Value) -> Option<Need> {
    let command = || tool_input.get("command").and_then(Value::as_str);
    match tool {
        "Bash" | "PowerShell" | "Monitor" => crate::route_guard::bash_commands(command()?)
            .iter()
            .find_map(|c| crate::route_dictionary::command_need(c)),
        _ => crate::route_dictionary::tool_need(tool),
    }
}

/// The advice for a call, asking the running hub. `None`: the call goes through untouched.
pub fn advise(
    tool: &str,
    tool_input: &Value,
    session: Option<&str>,
    visibility: &Visibility,
) -> Option<Advice> {
    let need = need_of(tool, tool_input)?;
    let hits: Vec<ServerHit> = ask_hub(need.query)?
        .into_iter()
        .filter(|hit| visibility.allows(&hit.server))
        .collect();
    let advice = advice_for(&need, &hits)?;
    // Without a conversation to remember it in, a refusal could never be lifted: note only.
    let advice = match (advice, session) {
        (Advice::Refuse(_), None) => advice_for(
            &Need {
                reach: Reach::Hint,
                ..need.clone()
            },
            &hits,
        )?,
        (advice, _) => advice,
    };
    match session {
        Some(session) if !first_time(&notes_path(), session, need.key, now_secs()) => None,
        _ => Some(advice),
    }
}

fn advice_for(need: &Need, hits: &[ServerHit]) -> Option<Advice> {
    match (verdict(hits), need.reach) {
        (Verdict::Sure(servers), Reach::Refuse) => {
            Some(Advice::Refuse(refusal(&servers, need.query)))
        }
        (Verdict::Sure(servers), Reach::Hint) => Some(Advice::Note(note(servers[0]))),
        (Verdict::Likely(hit), _) => Some(Advice::Note(note(hit))),
        (Verdict::Unknown, _) => None,
    }
}

fn verdict(hits: &[ServerHit]) -> Verdict<'_> {
    let Some(best) = hits.first() else {
        return Verdict::Unknown;
    };
    let close: Vec<&ServerHit> = hits
        .iter()
        .filter(|hit| hit.relevance >= best.relevance * CLEAR_LEAD)
        .collect();
    if close.iter().all(|hit| hit.coverage >= SURE_COVERAGE) {
        return Verdict::Sure(close);
    }
    if best.coverage >= LIKELY_COVERAGE {
        return Verdict::Likely(best);
    }
    Verdict::Unknown
}

fn call_text(hit: &ServerHit) -> String {
    format!(
        "mcphub_call {}",
        serde_json::json!({ "server": hit.server, "tool": hit.tool })
    )
}

fn refusal(servers: &[&ServerHit], query: &str) -> String {
    let mut reason = format!(
        "{} A connected McpHub server does this: {}.",
        DENY_MARKER,
        call_text(servers[0])
    );
    if let Some(other) = servers.get(1) {
        reason.push_str(&format!(" It can also be done with {}.", call_text(other)));
    }
    // The best tool is the search's guess: the server's other tools are one search away.
    reason.push_str(&format!(
        " Other tools of that server: mcphub_search {}.",
        serde_json::json!({ "server": servers[0].server, "query": query })
    ));
    reason.push_str(
        " If this command is still what the task needs (a case the server does not cover), \
         run it again unchanged: this note is given once per conversation.",
    );
    reason
}

fn note(hit: &ServerHit) -> String {
    format!(
        "{} Note: the connected McpHub server {} may do this ({}). Prefer it when it fits.",
        DENY_MARKER,
        hit.server,
        call_text(hit)
    )
}

// ─── The running hub ─────────────────────────────────────────────────────

/// The hub's servers for a need, best first. `None` when the hub does not answer.
fn ask_hub(query: &str) -> Option<Vec<ServerHit>> {
    let token = std::fs::read_to_string(crate::instance::hub_dir().join("auth-token")).ok()?;
    let address = SocketAddr::from(([127, 0, 0, 1], crate::instance::port()));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(READ_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(READ_TIMEOUT)).ok()?;
    let request = format!(
        "GET /api/route-hint?q={} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        encode_query(query),
        token.trim()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut reply = String::new();
    stream
        .take(MAX_REPLY_BYTES)
        .read_to_string(&mut reply)
        .ok()?;
    hits_from_reply(&reply)
}

fn hits_from_reply(reply: &str) -> Option<Vec<ServerHit>> {
    let (head, body) = reply.split_once("\r\n\r\n")?;
    if head.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    let body: Value = serde_json::from_str(body).ok()?;
    serde_json::from_value(body.get("hits")?.clone()).ok()
}

fn encode_query(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{:02X}", b),
        })
        .collect()
}

// ─── Notes already given ─────────────────────────────────────────────────

fn notes_path() -> PathBuf {
    crate::instance::hub_dir().join(NOTES_FILE)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// True the first time a conversation meets a need (and remembers it); false afterwards.
/// A notes file that cannot be read starts empty; one that cannot be written means every
/// call is a first time, which only repeats a note.
fn first_time(path: &Path, session: &str, key: &str, now: u64) -> bool {
    let mut notes: HashMap<String, u64> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    notes.retain(|_, at| now.saturating_sub(*at) < NOTE_LIFETIME_SECS);
    let id = format!("{}|{}", session, key);
    if notes.contains_key(&id) {
        return false;
    }
    notes.insert(id, now);
    if let Ok(text) = serde_json::to_string(&notes) {
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hit(server: &str, relevance: f64, coverage: f64) -> ServerHit {
        ServerHit {
            server: server.into(),
            tool: format!("{}_tool", server),
            relevance,
            coverage,
        }
    }

    fn need(reach: Reach) -> Need {
        Need {
            key: "simctl-screenshot",
            query: "iOS simulator screenshot",
            reach,
        }
    }

    #[test]
    fn sure_only_when_every_close_server_does_the_whole_job() {
        let clear = [hit("sim", 10.0, 1.0), hit("other", 5.0, 0.5)];
        assert_eq!(verdict(&clear), Verdict::Sure(vec![&clear[0]]));
        let twins = [hit("sim", 10.0, 1.0), hit("twin", 9.0, 1.0)];
        assert_eq!(verdict(&twins), Verdict::Sure(vec![&twins[0], &twins[1]]));
        let common_words = [hit("sim", 10.0, 1.0), hit("noise", 8.0, 0.5)];
        assert_eq!(verdict(&common_words), Verdict::Likely(&common_words[0]));
        let weak = [hit("sim", 10.0, 0.5)];
        assert_eq!(verdict(&weak), Verdict::Unknown);
        assert_eq!(verdict(&[]), Verdict::Unknown);
    }

    #[test]
    fn refusal_names_the_best_server_and_how_to_go_on() {
        let twins = [hit("sim", 10.0, 1.0), hit("twin", 9.0, 1.0)];
        let Some(Advice::Refuse(reason)) = advice_for(&need(Reach::Refuse), &twins) else {
            panic!("refusal expected");
        };
        assert!(reason.starts_with(DENY_MARKER));
        assert!(reason.contains(r#"{"server":"sim","tool":"sim_tool"}"#));
        assert!(reason.contains(r#"{"server":"twin","tool":"twin_tool"}"#));
        assert!(reason.contains("run it again unchanged"));
        assert!(
            reason.contains(r#"mcphub_search {"query":"iOS simulator screenshot","server":"sim"}"#)
        );
        // A need the dictionary only lets it mention never refuses.
        assert!(matches!(
            advice_for(&need(Reach::Hint), &twins),
            Some(Advice::Note(_))
        ));
    }

    #[test]
    fn needs_read_from_commands_and_tools() {
        let bash = |c: &str| need_of("Bash", &json!({ "command": c })).map(|n| n.key);
        assert_eq!(
            bash("cd app && xcrun simctl io booted screenshot /tmp/a.png"),
            Some("simctl-screenshot")
        );
        assert_eq!(bash("ls -la"), None);
        assert_eq!(
            need_of("WebSearch", &json!({ "query": "x" })).map(|n| n.reach),
            Some(Reach::Refuse)
        );
        assert_eq!(need_of("Agent", &json!({})), None);
    }

    #[test]
    fn a_note_is_given_once_per_conversation_and_need_for_a_day() {
        let dir = std::env::temp_dir().join(format!("mcphub-route-notes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(NOTES_FILE);
        assert!(first_time(&path, "s1", "lighthouse", 1_000));
        assert!(!first_time(&path, "s1", "lighthouse", 1_001));
        assert!(first_time(&path, "s2", "lighthouse", 1_002));
        assert!(first_time(&path, "s1", "deps-audit", 1_003));
        assert!(first_time(
            &path,
            "s1",
            "lighthouse",
            1_000 + NOTE_LIFETIME_SECS
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hub_reply_read_or_ignored() {
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{\"hits\":[{\"server\":\"a\",\"tool\":\"t\",\"relevance\":2.0,\"coverage\":1.0}]}";
        assert_eq!(hits_from_reply(ok).unwrap()[0].server, "a");
        assert!(hits_from_reply("HTTP/1.1 401 Unauthorized\r\n\r\n{}").is_none());
        assert!(hits_from_reply("garbage").is_none());
        assert_eq!(encode_query("iOS sim/é"), "iOS%20sim%2F%C3%A9");
    }
}
