//! Per-invocation, explicitly enrolled MCP form requests. No global last-client routing.
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub struct Question {
    pub params: Value,
    pub answer: oneshot::Sender<Value>,
}
pub type Peer = mpsc::Sender<Question>;
tokio::task_local! {
    pub static PEER:Peer;
    pub static SESSION:Option<Session>;
}
pub fn active() -> Option<Session> {
    SESSION.try_with(Clone::clone).ok().flatten()
}
pub fn enrolled(server: &str, tool: &str) -> bool {
    templates(server, tool).is_some()
}
fn templates(server: &str, tool: &str) -> Option<Value> {
    let file = crate::instance::hub_dir().join("forms.json");
    if !file.try_exists().ok()? {
        return None;
    }
    let mut policy: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let forms = policy.get_mut(server)?.get_mut(tool)?;
    forms["forms"].as_array()?;
    Some(forms.take())
}
pub fn enabled(server: &str) -> bool {
    let file = crate::instance::hub_dir().join("forms.json");
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|policy| policy.get(server).is_some_and(Value::is_object))
}
#[derive(Clone)]
pub struct Session {
    server: String,
    tool: String,
    profile: Option<String>,
    policy: Arc<Value>,
    peer: Option<Peer>,
    rounds: Arc<AtomicUsize>,
    confidential: Arc<std::sync::Mutex<Vec<Value>>>,
}
impl Session {
    pub fn capture(server: &str, tool: &str, owner: bool) -> Option<Self> {
        if !owner || server != crate::child::pin_key(server) {
            return None;
        }
        let policy = templates(server, tool)?;
        let peer = PEER.try_with(Clone::clone).ok();
        if peer.is_none() && policy["native"] != true {
            return None;
        }
        Some(Self {
            server: server.into(),
            tool: tool.into(),
            profile: crate::proxy::current_profile(),
            policy: Arc::new(policy),
            peer,
            rounds: Arc::default(),
            confidential: Arc::default(),
        })
    }
    pub fn current(&self, server: &str) -> bool {
        server == self.server
            && templates(server, &self.tool).as_ref() == Some(self.policy.as_ref())
            && crate::toolguard::block_reason(server, &self.tool, None, self.profile.as_deref())
                .is_none()
    }
    pub fn continuation(&self) -> bool {
        self.policy["includedContinuation"] == true
    }
    pub async fn ask(&self, params: &Value) -> Value {
        if self.rounds.fetch_add(1, Ordering::Relaxed) >= 4
            || !self.current(&self.server)
            || !self.policy["forms"]
                .as_array()
                .is_some_and(|forms| forms.contains(params))
            || !valid_request(params)
        {
            return decline();
        }
        let mut prompt = params.clone();
        prompt["message"] = json!(format!(
            "{} / {}\n{}",
            self.server,
            self.tool,
            params["message"].as_str().unwrap_or_default()
        ));
        let request = async {
            if let Some(peer) = &self.peer {
                let (answer, rx) = oneshot::channel();
                peer.send(Question {
                    params: prompt,
                    answer,
                })
                .await
                .ok()?;
                rx.await.ok()
            } else {
                native(&prompt).await
            }
        };
        let Ok(Some(reply)) = tokio::time::timeout(Duration::from_secs(90), request).await else {
            return cancel();
        };
        if !self.current(&self.server) {
            return cancel();
        }
        let safe = checked_answer(params, &reply).unwrap_or_else(decline);
        self.protect(&safe["content"]);
        safe
    }
    pub fn protect(&self, value: &Value) {
        match value {
            Value::Object(map) => map.values().for_each(|item| self.protect(item)),
            Value::Array(values) => values.iter().for_each(|item| self.protect(item)),
            Value::Null => {}
            other => {
                if other.as_str() != Some("") {
                    self.confidential
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(other.clone())
                }
            }
        }
    }
    pub fn reflects(&self, value: &Value) -> bool {
        let protected = self
            .confidential
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !protected.is_empty() && reflects_answer(value, &protected, true)
    }
}
fn reflects_answer(value: &Value, protected: &[Value], root: bool) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, item)| {
            !(root && key == "isError" && item.is_boolean())
                && reflects_answer(item, protected, false)
        }),
        Value::Array(values) => values
            .iter()
            .any(|item| reflects_answer(item, protected, false)),
        Value::String(text) => protected.iter().any(|answer| {
            if let Some(content) = answer.as_str() {
                return text.contains(content);
            }
            let token = answer.to_string();
            text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '.' | '-' | '_'))
                .any(|part| part == token)
        }),
        _ => protected.contains(value),
    }
}
#[test]
fn response_metadata_is_not_a_form_echo() {
    let answers = [json!(false), json!(5), json!("private meeting")];
    let completed =
        json!({"isError":false,"content":[{"type":"text","text":"scheduled 15 events"}]});
    assert!(!reflects_answer(&completed, &answers, true));
    for leaked in [
        json!({"reminder":false}),
        json!({"length":5}),
        json!("scheduled private meeting"),
        json!("reminder=false"),
    ] {
        assert!(reflects_answer(
            &json!({"isError":false,"structuredContent":leaked}),
            &answers,
            true
        ));
    }
}
pub fn decline() -> Value {
    json!({"action":"decline"})
}
pub fn cancel() -> Value {
    json!({"action":"cancel"})
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
async fn native(params: &Value) -> Option<Value> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    static SINGLE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = SINGLE.try_lock().ok()?;
    let _dialog = crate::proxy::DialogOpen::enter();
    let mut process = tokio::process::Command::new(std::env::current_exe().ok()?)
        .arg("_form")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    process
        .stdin
        .take()?
        .write_all(&serde_json::to_vec(params).ok()?)
        .await
        .ok()?;
    let output = process.wait_with_output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?.trim_end();
    serde_json::from_str(text.strip_prefix("code:")?).ok()
}
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
async fn native(_: &Value) -> Option<Value> {
    None
}

fn clean(text: &str) -> bool {
    if text.len()>4096 || text.chars().any(|c|c.is_control() && c!='\n' || matches!(c,'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')){return false}
    let normalized: String = text
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    !text.split(|ch: char| !ch.is_alphanumeric()).any(|part| {
        matches!(
            part.to_lowercase().as_str(),
            "pin"
                | "sms"
                | "tan"
                | "otp"
                | "totp"
                | "passcode"
                | "cvv"
                | "cvc"
                | "2fa"
                | "mfa"
                | "password"
                | "secret"
                | "token"
                | "iban"
                | "pan"
        )
    }) && !crate::redaction::is_sensitive_key(text)
        && !crate::redaction::looks_like_secret_value(text)
        && ![
            "motdepasse",
            "password",
            "secret",
            "passphrase",
            "token",
            "onetime",
            "otp",
            "apikey",
            "cléapi",
            "cleapi",
            "creditcard",
            "cartebancaire",
            "cvv",
            "cvc",
            "iban",
            "2fa",
            "mfa",
            "passcode",
            "verificationcode",
            "codeverification",
            "codedeverification",
            "codedevérification",
            "codeunique",
            "recovery",
            "pincode",
            "codepin",
            "codesms",
            "smscode",
            "securitycode",
            "codedesécurité",
            "codedesecurite",
            "numérodecarte",
            "numerodecarte",
            "cardnumber",
            "pinvalue",
            "enterpin",
            "privatekey",
            "bearer",
            "jeton",
        ]
        .iter()
        .any(|word| normalized.contains(word))
        && !text
            .split_whitespace()
            .any(crate::redaction::looks_like_secret_value)
        && !(text.len() >= 12
            && text.chars().filter(char::is_ascii_digit).count() >= 12
            && text
                .chars()
                .all(|c| c.is_ascii_digit() || c == ' ' || c == '-'))
}
fn safe_tree(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().all(|(k, v)| clean(k) && safe_tree(v)),
        Value::Array(values) => values.iter().all(safe_tree),
        Value::String(s) => clean(s),
        _ => true,
    }
}
fn keys(value: &Value, allowed: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.keys().all(|k| allowed.contains(&k.as_str())))
}
fn choices(schema: &Value, multi: bool) -> Option<Vec<&str>> {
    let titled = if multi { "anyOf" } else { "oneOf" };
    let values = if let Some(items) = schema.get("enum") {
        if schema.get(titled).is_some() {
            return None;
        }
        let options: Vec<_> = items
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<_>>()?;
        if let Some(names) = schema.get("enumNames") {
            if names.as_array()?.len() != options.len()
                || !names.as_array()?.iter().all(Value::is_string)
            {
                return None;
            }
        }
        options
    } else {
        schema
            .get(titled)?
            .as_array()?
            .iter()
            .map(|item| {
                if !keys(item, &["const", "title"]) || !item["title"].is_string() {
                    return None;
                }
                item["const"].as_str()
            })
            .collect::<Option<Vec<_>>>()?
    };
    (!values.is_empty()
        && values.len() <= 128
        && values
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == values.len())
    .then_some(values)
}
fn valid_request(params: &Value) -> bool {
    if !keys(params, &["mode", "message", "requestedSchema"])
        || params.get("mode").is_some_and(|v| v != "form")
        || !params["message"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
        || params.to_string().len() > 32768
        || !safe_tree(params)
    {
        return false;
    }
    let schema = &params["requestedSchema"];
    if !keys(
        schema,
        &[
            "type",
            "properties",
            "required",
            "$schema",
            "additionalProperties",
        ],
    ) || schema["type"] != "object"
        || schema
            .get("additionalProperties")
            .is_some_and(|v| v != false)
    {
        return false;
    }
    if serde_json::from_value::<rmcp::model::ElicitationSchema>(schema.clone()).is_err() {
        return false;
    }
    let Some(fields) = schema["properties"].as_object() else {
        return false;
    };
    if fields.len() > 32
        || fields.is_empty()
        || schema.get("required").is_some_and(|r| {
            !r.as_array().is_some_and(|a| {
                a.iter()
                    .all(|k| k.as_str().is_some_and(|key| fields.contains_key(key)))
            })
        })
    {
        return false;
    }
    fields.iter().all(|(name, s)| {
        if name.trim().is_empty()
            || matches!(name.as_str(), "__proto__" | "prototype" | "constructor")
            || !keys(
                s,
                &[
                    "type",
                    "title",
                    "description",
                    "minimum",
                    "maximum",
                    "minLength",
                    "maxLength",
                    "minItems",
                    "maxItems",
                    "enum",
                    "enumNames",
                    "oneOf",
                    "default",
                    "items",
                    "format",
                ],
            )
        {
            return false;
        }
        let ok = match s["type"].as_str() {
            Some("string") if s.get("enum").is_some() || s.get("oneOf").is_some() => {
                choices(s, false).is_some()
            }
            Some("string") => s
                .get("format")
                .is_none_or(|f| matches!(f.as_str(), Some("date" | "date-time" | "email" | "uri"))),
            Some("array") => {
                keys(&s["items"], &["type", "enum", "anyOf"])
                    && choices(&s["items"], true).is_some()
            }
            Some("number" | "integer" | "boolean") => true,
            _ => false,
        };
        ok && s.get("default").is_none_or(|v| valid_field(s, v))
    })
}
fn valid_field(s: &Value, v: &Value) -> bool {
    let count_ok = |n: usize, low: &str, high: &str| {
        n as u64 >= s[low].as_u64().unwrap_or(0) && n as u64 <= s[high].as_u64().unwrap_or(u64::MAX)
    };
    match s["type"].as_str() {
        Some("boolean") => v.is_boolean(),
        Some("integer" | "number") => v.as_f64().is_some_and(|n| {
            n.is_finite()
                && (s["type"] == "number" || v.is_i64())
                && n.abs() <= 9007199254740991.0
                && s["minimum"].as_f64().is_none_or(|min| n >= min)
                && s["maximum"].as_f64().is_none_or(|max| n <= max)
        }),
        Some("string") => v.as_str().is_some_and(|text| {
            if !clean(text) || !count_ok(text.chars().count(), "minLength", "maxLength") {
                return false;
            }
            if let Some(values) = choices(s, false) {
                return values.contains(&text);
            }
            match s["format"].as_str() {
                Some("date") => time::Date::parse(
                    text,
                    time::macros::format_description!("[year]-[month]-[day]"),
                )
                .is_ok(),
                Some("date-time") => time::OffsetDateTime::parse(
                    text,
                    &time::format_description::well_known::Rfc3339,
                )
                .is_ok(),
                Some("email") => {
                    !text.chars().any(char::is_whitespace)
                        && text.split_once('@').is_some_and(|(local, domain)| {
                            !local.is_empty()
                                && !domain.contains('@')
                                && domain.contains('.')
                                && !domain.starts_with('.')
                                && !domain.ends_with('.')
                        })
                }
                Some("uri") => reqwest::Url::parse(text).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none()
                }),
                None => true,
                _ => false,
            }
        }),
        Some("array") => v.as_array().is_some_and(|list| {
            let Some(values) = choices(&s["items"], true) else {
                return false;
            };
            count_ok(list.len(), "minItems", "maxItems")
                && list.iter().enumerate().all(|(i, value)| {
                    !list[..i].contains(value)
                        && value.as_str().is_some_and(|t| values.contains(&t))
                })
        }),
        _ => false,
    }
}
fn checked_answer(params: &Value, reply: &Value) -> Option<Value> {
    if !keys(reply, &["action", "content"]) {
        return None;
    }
    match reply["action"].as_str()? {
        "decline" => Some(decline()),
        "cancel" => Some(cancel()),
        "accept" => {
            let schema = &params["requestedSchema"];
            let content = reply["content"].as_object()?;
            if !safe_tree(&reply["content"])
                || schema["required"].as_array().is_some_and(|a| {
                    a.iter()
                        .any(|name| !content.contains_key(name.as_str().unwrap_or_default()))
                })
            {
                return None;
            }
            content
                .iter()
                .all(|(key, value)| valid_field(&schema["properties"][key], value))
                .then(|| reply.clone())
        }
        _ => None,
    }
}

pub async fn relay(
    question: Question,
    lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::io::Stdin>>,
    stdout: &mut tokio::io::Stdout,
    backlog: &mut std::collections::VecDeque<String>,
    parent: &Value,
) {
    use tokio::io::AsyncWriteExt;
    let mut random = [0u8; 16];
    if getrandom::fill(&mut random).is_err() {
        return;
    }
    let id = json!(format!("form-{:032x}", u128::from_be_bytes(random)));
    let Question { params, mut answer } = question;
    let request = json!({"jsonrpc":"2.0","id":id,"method":"elicitation/create","params":params});
    if stdout
        .write_all(format!("{request}\n").as_bytes())
        .await
        .is_err()
        || stdout.flush().await.is_err()
    {
        return;
    }
    loop {
        let incoming = tokio::select! {_ = answer.closed()=>return,line=lines.next_line()=>line};
        let Ok(Some(line)) = incoming else { return };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        if msg["jsonrpc"] != "2.0" {
            return;
        }
        if msg.get("method").is_none() {
            if msg["id"] == id {
                if msg.get("error").is_none() {
                    let _ = answer.send(msg["result"].clone());
                }
                return;
            }
            continue;
        }
        if msg["method"] == "notifications/cancelled" && msg["params"]["requestId"] == *parent {
            return;
        }
        let full = backlog.len() >= 32 || line.len() > 1024 * 1024;
        backlog.push_back(line);
        if full {
            return;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn form() -> Value {
        json!({"message":"Schedule a meeting","requestedSchema":{"type":"object","properties":{
            "topic":{"type":"string","maxLength":40},"date":{"type":"string","format":"date"},
            "length":{"type":"integer","minimum":1,"maximum":60},"confirm":{"type":"boolean"},
            "place":{"type":"string","oneOf":[{"const":"local","title":"In person"},{"const":"online","title":"Remote"}]},
            "days":{"type":"array","minItems":1,"items":{"type":"string","enum":["Mon","Tue"]}}
        },"required":["date","confirm"]}})
    }
    #[test]
    fn constrained_answers() {
        let params = form();
        assert!(valid_request(&params));
        let reply = json!({"action":"accept","content":{"date":"2024-02-29","topic":"Meeting","confirm":false,"length":30,"place":"local","days":["Mon","Tue"]}});
        assert_eq!(checked_answer(&params, &reply), Some(reply.clone()));
        for (key, value) in [
            ("date", json!("2025-02-29")),
            ("confirm", json!("true")),
            ("length", json!(61)),
            ("length", json!(2.5)),
            ("place", json!("unknown")),
            ("days", json!(["Tue", "Tue"])),
            ("days", json!(["Sun"])),
            ("extra", json!(1)),
            ("topic", json!("Bearer abc")),
        ] {
            let mut bad = reply.clone();
            bad["content"][key] = value;
            assert!(checked_answer(&params, &bad).is_none(), "{key}");
        }
        assert_eq!(
            checked_answer(
                &params,
                &json!({"action":"decline","content":{"topic":"ignored"}})
            ),
            Some(decline())
        );
        assert!(checked_answer(&params, &json!({"action":"accept","content":{}})).is_none());
    }
    #[test]
    fn unsafe_and_nested_prompts_are_refused() {
        for label in [
            "Code PIN",
            "PIN",
            "pin",
            "Code SMS",
            "codePin",
            "SMS Code",
            "code de sécurité",
            "API key",
            "One-time password",
            "Mot de passe",
            "OTP",
            "jeton",
            "clé API",
            "CVV",
            "code de vérification",
            "pa\u{200b}ssword",
        ] {
            let mut q = form();
            q["requestedSchema"]["properties"]["topic"]["description"] = json!(label);
            assert!(!valid_request(&q), "{label}");
        }
        let mut q = form();
        q["requestedSchema"]["properties"]["topic"] = json!({"type":"object"});
        assert!(!valid_request(&q));
        let mut q = form();
        q["mode"] = json!("url");
        assert!(!valid_request(&q));
    }
}
