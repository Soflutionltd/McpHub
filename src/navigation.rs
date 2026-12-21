//! Coordination only. The browser remains the authority for tab ownership and visibility.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const META: &str = "com.soflution.mcphub/navigation";
const TTL: Duration = Duration::from_secs(600);
const VERIFY:&str="Read this tab with fl_snapshot and verify the previous effect before continuing. Never replay a submission.";
const WAIT:&str="This tab is waiting for a person. Check its focus status, use fl_show with wait if needed, then read fl_snapshot.";

#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<HashMap<(String, String), Entry>>>);
struct Entry {
    owner: String,
    generation: u64,
    project: Option<String>,
    origin: Option<String>,
    challenge: bool,
    prefill_ready: bool,
    uncertain: bool,
    process: Option<String>,
    confirmed_steps: u64,
    focus: &'static str,
    last: Instant,
    busy: bool,
    delivered: Arc<AtomicBool>,
}
impl Entry {
    fn new(owner: String, generation: u64) -> Self {
        Self {
            owner,
            generation,
            project: crate::call_trace::current().map(|t| t.session),
            origin: None,
            challenge: false,
            prefill_ready: false,
            uncertain: false,
            process: None,
            confirmed_steps: 0,
            focus: "none",
            last: Instant::now(),
            busy: false,
            delivered: Arc::new(AtomicBool::new(true)),
        }
    }
}
pub struct Ticket {
    journal: Journal,
    scope: String,
    owner: String,
    tab: Option<String>,
    generation: u64,
    project: Option<String>,
    implicit: bool,
    ephemeral: bool,
    has_actions: bool,
    delivered: Arc<AtomicBool>,
    done: bool,
}
fn tab_id(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        s.len() <= 16
            && s.strip_prefix('t')
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
    })
}
// Only the dedicated browser tool can prefill. Never infer safe fields from
// page text or allow an action batch through a human handoff.
fn prefill_matches(entry: &Entry, args: &Value) -> bool {
    let Some(origin) = args["origin"].as_str() else {
        return false;
    };
    entry.prefill_ready
        && origin.starts_with("https://")
        && entry.origin.as_deref() == Some(&format!("{:x}", Sha256::digest(origin)))
        && args.as_object().is_some_and(|obj| obj.len() == 3)
        && args["fields"].as_array().is_some_and(|fields| {
            (1..=32).contains(&fields.len())
                && fields.iter().all(|field| {
                    field.as_object().is_some_and(|obj| obj.len() == 2)
                        && field["ref"]
                            .as_str()
                            .and_then(|id| id.strip_prefix('e'))
                            .is_some_and(|id| {
                                !id.is_empty()
                                    && id.len() <= 9
                                    && id.bytes().all(|b| b.is_ascii_digit())
                            })
                        && field["value"].as_str().is_some_and(|value| {
                            !value.trim().is_empty()
                                && value.len() <= 1024
                                && !value.chars().any(char::is_control)
                        })
                })
        })
}
fn write(tool: &str) -> bool {
    !matches!(
        tool,
        "fl_snapshot"
            | "fl_screenshot"
            | "fl_tabs"
            | "fl_show"
            | "fl_release"
            | "fl_close"
            | "fl_console"
            | "fl_network"
            | "fl_downloads"
    )
}
impl Journal {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), Entry>> {
        let mut map = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, entry| entry.busy || entry.last.elapsed() < TTL);
        map
    }
    pub fn close(&self, owner: &str) {
        self.lock().retain(|_, entry| entry.owner != owner)
    }
    pub fn start(
        &self,
        scope: String,
        owner: String,
        tool: &str,
        args: &Value,
        generation: u64,
    ) -> Result<Ticket, &'static str> {
        let tab = tab_id(&args["tab"]).map(str::to_owned);
        if tool == "fl_prefill" && tab.is_none() {
            return Err(VERIFY);
        }
        let ephemeral = tool == "fl_open" && args["close"] == true;
        let has_actions = args["actions"].as_array().is_some_and(|v| !v.is_empty());
        let implicit = tool == "fl_open" && tab.is_none() && (!ephemeral || has_actions);
        let delivered = Arc::new(AtomicBool::new(true));
        let mut store = self.lock();
        // fl_open can reuse any owned tab. Reserve the scope until its actual tab is known.
        let reservation_key = (scope.clone(), String::new());
        if let Some(pending) = store.get(&reservation_key) {
            if pending.busy && (implicit || tab.is_some()) {
                return Err("Wait for the current browser navigation to finish.");
            }
            if !pending.busy
                && (pending.uncertain || !pending.delivered.load(Ordering::Acquire))
                && write(tool)
            {
                return Err(VERIFY);
            }
        }
        let project = crate::call_trace::current().map(|t| t.session);
        if implicit {
            if store.len() >= 4096 {
                return Err("Navigation tracking is full.");
            }
            for (_, entry) in store.iter().filter(|((key, _), _)| key == &scope) {
                if entry.challenge {
                    return Err(WAIT);
                }
                if entry.busy
                    || !entry.delivered.load(Ordering::Acquire)
                    || entry.uncertain
                    || entry.generation != generation
                    || entry.project != project
                {
                    return Err(VERIFY);
                }
            }
            let mut reservation = Entry::new(owner.clone(), generation);
            reservation.busy = true;
            reservation.delivered = delivered.clone();
            store.insert((scope.clone(), String::new()), reservation);
        }
        if let Some(tab) = &tab {
            let key = (scope.clone(), tab.clone());
            if !store.contains_key(&key) && store.len() >= 4096 {
                return Err("Navigation tracking is full. Close an unused tab before continuing.");
            }
            let entry = store
                .entry(key)
                .or_insert_with(|| Entry::new(owner.clone(), generation));
            if entry.busy {
                return Err("Another operation is still running in this tab. Wait for its result. Nothing was sent.");
            }
            entry.uncertain |= !entry.delivered.load(Ordering::Acquire);
            if write(tool) {
                if tool == "fl_prefill" {
                    if !prefill_matches(entry, args) {
                        return Err(VERIFY);
                    }
                } else if entry.challenge {
                    return Err(WAIT);
                }
                if entry.uncertain || entry.generation != generation || entry.project != project {
                    return Err(VERIFY);
                }
            }
            entry.prefill_ready = false;
            entry.busy = true;
            entry.delivered = delivered.clone();
        }
        Ok(Ticket {
            journal: self.clone(),
            scope,
            owner,
            tab,
            generation,
            project,
            implicit,
            ephemeral,
            has_actions,
            delivered,
            done: false,
        })
    }
}
// This guard belongs to the requester, while Ticket belongs to the detached supervisor.
pub struct Receipt(Arc<AtomicBool>);
impl Receipt {
    pub fn delivered(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
impl Ticket {
    pub fn receipt(&self) -> Option<Receipt> {
        if self.tab.is_none() && !self.implicit {
            return None;
        }
        self.delivered.store(false, Ordering::Release);
        Some(Receipt(self.delivered.clone()))
    }
    pub fn finish(mut self, tool: &str, outcome: &mut Result<Value, String>) {
        let failed = outcome.as_ref().map_or(true, |v| v["isError"] == true);
        if self.ephemeral {
            // A disposable context is closed by the browser even when it saw a challenge.
            if self.implicit && !failed {
                if let Some(entry) = self
                    .journal
                    .lock()
                    .get_mut(&(self.scope.clone(), String::new()))
                {
                    entry.busy = false;
                }
                self.done = true;
            }
            return;
        }
        let signal = outcome
            .as_ref()
            .ok()
            .and_then(|v| v.get("_meta"))
            .and_then(|m| m.get(META))
            .filter(|n| n["version"] == 1);
        let Some(tab) = self
            .tab
            .clone()
            .or_else(|| signal.and_then(|m| tab_id(&m["tab"])).map(str::to_owned))
        else {
            return;
        };
        let signal = signal.filter(|m| tab_id(&m["tab"]) == Some(&tab));

        let mut store = self.journal.lock();
        self.done = true;
        if self.implicit && store.remove(&(self.scope.clone(), String::new())).is_none() {
            return;
        }
        let key = (self.scope.clone(), tab);
        if self.tab.is_none() && store.get(&key).is_some_and(|entry| entry.busy) {
            return;
        }
        if !failed && matches!(tool, "fl_release" | "fl_close") {
            store.remove(&key);
            return;
        }
        if !store.contains_key(&key) && (self.tab.is_some() || store.len() >= 4096) {
            return;
        }
        let entry = store
            .entry(key)
            .or_insert_with(|| Entry::new(self.owner.clone(), self.generation));
        if self.tab.is_none() {
            entry.delivered = self.delivered.clone();
            entry.project.clone_from(&self.project);
        }
        entry.busy = false;
        entry.last = Instant::now();
        if failed && write(tool) {
            entry.uncertain = true;
        }
        if !failed && write(tool) {
            entry.confirmed_steps = entry.confirmed_steps.saturating_add(1);
        }
        if let Some(signal) = signal {
            let process = signal["generation"]
                .as_str()
                .filter(|s| s.len() == 36 && s.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit()));
            let restarted = entry.process.is_some() && entry.process.as_deref() != process;
            if restarted {
                entry.uncertain = true;
            }
            if let Some(process) = process {
                entry.process = Some(process.to_owned());
            }
            let origin = signal["origin"]
                .as_str()
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
            let moved = entry.origin.is_some() && entry.origin.as_deref() != origin;
            entry.focus = match signal["focus"].as_str() {
                Some("confirmed") => "confirmed",
                Some("requested") => "requested",
                Some("failed") => "failed",
                _ => "none",
            };
            match signal["kind"].as_str() {
                Some("captcha")
                    if !failed
                        && tool == "fl_snapshot"
                        && origin.is_some()
                        && process.is_some() =>
                {
                    entry.challenge = true;
                    entry.project = self.project.clone();
                    entry.generation = self.generation;
                    entry.uncertain = moved || restarted;
                    entry.prefill_ready = !entry.uncertain;
                }
                Some("captcha" | "3ds") => entry.challenge = true,
                Some("clear" | "code")
                    if !failed
                        && origin.is_some()
                        && process.is_some()
                        && tool == "fl_snapshot" =>
                {
                    entry.project = self.project.clone();
                    entry.challenge = false;
                    entry.uncertain = moved || restarted;
                    entry.generation = self.generation;
                }
                Some("unknown") => entry.uncertain = true,
                _ => {}
            }
            if !failed && tool == "fl_open" && !entry.challenge && entry.origin.is_none() {
                entry.generation = self.generation;
            }
            if let Some(origin) = origin {
                entry.origin = Some(origin.to_owned())
            }
        } else if !failed
            && tool == "fl_snapshot"
            && entry.process.is_none()
            && entry.origin.is_none()
            && !entry.challenge
        {
            entry.project = self.project.clone();
            // A legacy server can only acknowledge an ordinary re-read, never clear a known human gate.
            entry.uncertain = false;
            entry.generation = self.generation;
        }
        let cleared = tool == "fl_snapshot"
            && !failed
            && !entry.challenge
            && !entry.uncertain
            && entry.generation == self.generation;
        if entry.challenge || entry.uncertain || entry.generation != self.generation {
            if let Ok(value) = outcome {
                let note = if entry.prefill_ready {
                    "This tab is waiting for a person. Only fl_prefill for ordinary contact fields is available. Leave the CAPTCHA and submission to the user."
                } else if entry.challenge {
                    WAIT
                } else {
                    VERIFY
                };
                if let Some(blocks) = value.get_mut("content").and_then(Value::as_array_mut) {
                    blocks.push(json!({"type":"text","text":format!("McpHub (focus: {}, confirmed operations: {}): {note}",entry.focus,entry.confirmed_steps)}));
                }
            }
        }
        if cleared {
            if let Some(pending) = store.get_mut(&(self.scope.clone(), String::new())) {
                pending.uncertain = false;
                pending.project.clone_from(&self.project);
                pending.generation = self.generation;
                pending.delivered = self.delivered.clone();
            }
        }
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if self.implicit {
            let mut store = self.journal.lock();
            let key = (self.scope.clone(), String::new());
            if !self.has_actions {
                store.remove(&key);
            } else if let Some(entry) = store.get_mut(&key) {
                entry.busy = false;
                entry.uncertain = true;
            }
        }
        if let Some(tab) = &self.tab {
            if let Some(entry) = self
                .journal
                .lock()
                .get_mut(&(self.scope.clone(), tab.clone()))
            {
                entry.busy = false;
                entry.uncertain = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn start(j: &Journal, session: &str, tool: &str, g: u64) -> Result<Ticket, &'static str> {
        j.start(
            session.into(),
            session.into(),
            tool,
            &json!({"tab":"t4"}),
            g,
        )
    }
    fn signal(kind: &str, origin: char) -> Result<Value, String> {
        Ok(
            json!({"content":[],"_meta":{(META):{"version":1,"kind":kind,"generation":"a0000000-0000-0000-0000-000000000000","origin":origin.to_string().repeat(64),"focus":"requested","tab":"t4"}}}),
        )
    }
    #[test]
    fn prefill_is_single_use_bound_to_a_fresh_captcha_and_origin() {
        let journal = Journal::default();
        let origin = "https://example.test";
        let args = json!({"tab":"t4","origin":origin,"fields":[{"ref":"e8","value":"Example"}]});
        let prefill = |args: &Value| journal.start("a".into(), "a".into(), "fl_prefill", args, 1);
        let read = |kind| {
            let mut reply = signal(kind, 'a').unwrap();
            reply["_meta"][META]["origin"] = json!(format!("{:x}", Sha256::digest(origin)));
            start(&journal, "a", "fl_snapshot", 1)
                .unwrap()
                .finish("fl_snapshot", &mut Ok(reply));
        };
        assert!(prefill(&args).is_err());
        for kind in ["clear", "3ds", "unknown", "code"] {
            read(kind);
            assert!(prefill(&args).is_err());
        }
        read("captcha");
        assert_eq!(start(&journal, "a", "fl_act", 1).err(), Some(WAIT));
        for extra in [
            json!({"origin":"https://other.test"}),
            json!({"actions":[]}),
            json!({"fields":[{"ref":"e1","value":"text","do":"click"}]}),
            json!({"fields":[{"ref":"f2:e1","value":"text"}]}),
            json!({"fields":[{"ref":"e1","value":"text\n"}]}),
        ] {
            let mut invalid = args.clone();
            invalid
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(prefill(&invalid).is_err());
        }
        prefill(&args)
            .unwrap()
            .finish("fl_prefill", &mut Ok(json!({})));
        assert!(prefill(&args).is_err());
        assert_eq!(start(&journal, "a", "fl_act", 1).err(), Some(WAIT));
        read("captcha");
        read("3ds");
        assert!(prefill(&args).is_err());
        read("captcha");
        read("unknown");
        assert!(prefill(&args).is_err());
    }
    #[test]
    fn lost_snapshot_and_anonymous_write_require_a_delivered_read() {
        let j = Journal::default();
        let open = |args: &Value| j.start("a".into(), "a".into(), "fl_open", args, 1);
        open(&json!({"close":true}))
            .unwrap()
            .finish("fl_open", &mut signal("captcha", 'a'));
        assert!(j.lock().is_empty());
        let ticket = open(&json!({"actions":[{}],"snapshot":false})).unwrap();
        drop(ticket.receipt());
        ticket.finish("fl_open", &mut Ok(json!({})));
        assert_eq!(open(&json!({})).err(), Some(VERIFY));
        let snapshot = start(&j, "a", "fl_snapshot", 1).unwrap();
        drop(snapshot.receipt());
        snapshot.finish("fl_snapshot", &mut signal("clear", 'a'));
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(VERIFY));
        let again = start(&j, "a", "fl_snapshot", 1).unwrap();
        let mut receipt = again.receipt().unwrap();
        again.finish("fl_snapshot", &mut signal("clear", 'a'));
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(VERIFY));
        receipt.delivered();
        assert!(open(&json!({})).is_ok());
    }
    #[test]
    fn caller_dropped_before_late_success_still_needs_verification() {
        let j = Journal::default();
        let ticket = start(&j, "a", "fl_act", 1).unwrap();
        let receipt = ticket.receipt().unwrap();
        drop(receipt);
        ticket.finish("fl_act", &mut signal("clear", 'a'));
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(VERIFY));
        assert!(j
            .start("a".into(), "a".into(), "fl_open", &json!({}), 1)
            .is_err());
        start(&j, "a", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut signal("clear", 'a'));
        let opening = j
            .start("a".into(), "a".into(), "fl_open", &json!({}), 1)
            .unwrap();
        assert!(start(&j, "a", "fl_act", 1).is_err());
        drop(opening);
        let active = start(&j, "a", "fl_act", 1).unwrap();
        assert!(j
            .start("a".into(), "a".into(), "fl_open", &json!({}), 1)
            .is_err());
        drop(active);
    }
    #[test]
    fn human_gate_is_scoped_and_only_a_fresh_snapshot_can_clear_it() {
        let j = Journal::default();
        let mut reply = signal("captcha", 'a');
        j.start("a".into(), "a".into(), "fl_open", &json!({}), 1)
            .unwrap()
            .finish("fl_open", &mut reply);
        assert!(reply.unwrap().to_string().contains("focus: requested"));
        start(&j, "a", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut signal("unknown", 'a'));
        assert_eq!(
            j.start("a".into(), "a".into(), "fl_open", &json!({}), 1)
                .err(),
            Some(WAIT)
        );
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(WAIT));
        start(&j, "b", "fl_act", 1)
            .unwrap()
            .finish("fl_act", &mut signal("code", 'a'));
        assert!(start(&j, "b", "fl_mail_code", 1).is_ok());
        start(&j, "a", "fl_show", 1)
            .unwrap()
            .finish("fl_show", &mut signal("clear", 'a'));
        assert!(start(&j, "a", "fl_act", 1).is_err());
        start(&j, "a", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut signal("clear", 'b'));
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(VERIFY));
        start(&j, "a", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut signal("clear", 'b'));
        assert!(start(&j, "a", "fl_act", 1).is_ok());
        j.close("a");
        assert_eq!(j.lock().len(), 1);
    }
    #[test]
    fn concurrent_cancelled_failed_and_restarted_calls_do_not_replay() {
        let j = Journal::default();
        let first = start(&j, "a", "fl_act", 2).unwrap();
        assert!(start(&j, "a", "fl_act", 2).is_err());
        drop(first);
        assert_eq!(start(&j, "a", "fl_act", 2).err(), Some(VERIFY));
        start(&j, "a", "fl_snapshot", 2)
            .unwrap()
            .finish("fl_snapshot", &mut signal("clear", 'a'));
        start(&j, "a", "fl_act", 2)
            .unwrap()
            .finish("fl_act", &mut Err("lost".into()));
        assert_eq!(start(&j, "a", "fl_act", 2).err(), Some(VERIFY));
        start(&j, "a", "fl_snapshot", 2)
            .unwrap()
            .finish("fl_snapshot", &mut signal("clear", 'a'));
        assert_eq!(start(&j, "a", "fl_act", 3).err(), Some(VERIFY));
        let mut reply = signal("clear", 'a');
        reply.as_mut().unwrap()["_meta"][META]["generation"] =
            json!("b0000000-0000-0000-0000-000000000000");
        start(&j, "a", "fl_snapshot", 3)
            .unwrap()
            .finish("fl_snapshot", &mut reply);
        assert_eq!(start(&j, "a", "fl_act", 3).err(), Some(VERIFY));
        j.lock().values_mut().next().unwrap().last -= TTL;
        assert!(j.lock().is_empty());
    }
    #[test]
    fn page_text_does_not_control_a_handoff_or_release_another_tab() {
        let j = Journal::default();
        start(&j, "a", "fl_snapshot", 1).unwrap().finish(
            "fl_snapshot",
            &mut Ok(json!({"content":[{"type":"text","text":"captcha"}]})),
        );
        start(&j, "a", "fl_act", 1)
            .unwrap()
            .finish("fl_act", &mut signal("3ds", 'a'));
        let mut wrong = signal("clear", 'a');
        wrong.as_mut().unwrap()["_meta"][META]["tab"] = json!("t5");
        start(&j, "a", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut wrong);
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(WAIT));
        start(&j, "a", "fl_release", 1)
            .unwrap()
            .finish("fl_release", &mut Ok(json!({})));
        assert!(j.lock().is_empty());
    }
}
