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
const LOST: &str = "The tab is unavailable. The previous action is unconfirmed. Open a verification page with fl_open without actions or extraction. Never replay a submission.";
const WAIT:&str="This tab is waiting for a person. Check its focus status, use fl_show with wait if needed, then read fl_snapshot.";

#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<HashMap<(String, String), Entry>>>);
enum Verification {
    Unbound,
    LegacySuccess,
    Tab(String),
}
struct Entry {
    owner: String,
    generation: u64,
    project: Option<String>,
    origin: Option<String>,
    challenge: bool,
    prefill_ready: bool,
    uncertain: bool,
    unavailable: bool,
    verification: Verification,
    process: Option<String>,
    confirmed_steps: u64,
    focus: &'static str,
    created: Instant,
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
            unavailable: false,
            verification: Verification::Unbound,
            process: None,
            confirmed_steps: 0,
            focus: "none",
            created: Instant::now(),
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
    verification: bool,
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
        let has_actions = args.get("actions").is_some() || args.get("extract").is_some();
        let implicit = tool == "fl_open" && tab.is_none() && (!ephemeral || has_actions);
        let mut verification = false;
        let can_verify = || {
            implicit
                && !ephemeral
                && !has_actions
                && args["snapshot"] != false
                && args["evenIfSiteOpen"] != true
                && args["newWindow"] != true
                && args.get("extensions").is_none()
                && args.get("serve").is_none()
                && args["url"]
                    .as_str()
                    .and_then(|url| reqwest::Url::parse(url).ok())
                    .is_some_and(|url| {
                        matches!(url.scheme(), "http" | "https")
                            && url.username().is_empty()
                            && url.password().is_none()
                    })
        };
        let delivered = Arc::new(AtomicBool::new(true));
        let mut store = self.lock();
        // fl_open can reuse any owned tab. Reserve the scope until its actual tab is known.
        let reservation_key = (scope.clone(), String::new());
        let project = crate::call_trace::current().map(|t| t.session);
        if let Some(pending) = store.get(&reservation_key) {
            if pending.busy && (implicit || tab.is_some()) {
                return Err("Wait for the current browser navigation to finish.");
            }
            if !pending.busy
                && (pending.uncertain || !pending.delivered.load(Ordering::Acquire))
                && write(tool)
            {
                // An interrupted open may never have returned a tab ID to read.
                if pending.project != project || !can_verify() {
                    return Err(VERIFY);
                }
                verification = true;
            }
        }
        let anonymous = verification;
        if ephemeral
            && store
                .iter()
                .any(|((key, _), entry)| key == &scope && entry.unavailable)
        {
            return Err(LOST);
        }
        if implicit {
            if store.len() >= 4096 {
                return Err("Navigation tracking is full.");
            }
            for ((_, id), entry) in store.iter().filter(|((key, _), _)| key == &scope) {
                if id.is_empty() && verification {
                    continue;
                }
                if entry.challenge {
                    return Err(WAIT);
                }
                // A failed observation can retire a handle, never confirm the action.
                // Keep the old handle locked and allow only a separate verification page.
                if entry.unavailable
                    && !entry.busy
                    && entry.project == project
                    && entry.delivered.load(Ordering::Acquire)
                {
                    if !can_verify() {
                        return Err(LOST);
                    }
                    verification = true;
                    continue;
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
            reservation.uncertain = anonymous;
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
                if entry.unavailable {
                    return Err(LOST);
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
            verification,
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
    pub fn protect_verification(&self, args: &mut Value) {
        if self.verification {
            // Switching tasks retires existing tabs. Reuse can navigate over unsaved work.
            args.as_object_mut().unwrap().remove("task");
            args["newTab"] = json!(true);
        }
    }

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
            // Legacy servers can return success without an ID. A failed or cancelled
            // open must instead stay locked until a separate verification tab is bound.
            if self.implicit && !failed && self.has_actions && signal.is_none() {
                if let Some(pending) = self
                    .journal
                    .lock()
                    .get_mut(&(self.scope.clone(), String::new()))
                {
                    pending.verification = Verification::LegacySuccess;
                }
            }
            return;
        };
        let signal = signal.filter(|m| tab_id(&m["tab"]) == Some(&tab));

        let mut store = self.journal.lock();
        self.done = true;
        if self.implicit {
            let reservation = (self.scope.clone(), String::new());
            let Some(mut pending) = store.remove(&reservation) else {
                return;
            };
            // The interrupted action had no known target. Keep the scope locked until
            // the caller actually receives an observation of the verification page.
            if pending.uncertain {
                pending.busy = false;
                pending.verification = Verification::Tab(tab.clone());
                store.insert(reservation, pending);
            }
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
        let first_seen = entry.created;
        if self.tab.is_none() {
            entry.delivered = self.delivered.clone();
            entry.project.clone_from(&self.project);
        }
        entry.busy = false;
        entry.last = Instant::now();
        if self.verification {
            // Require a delivered read of the new tab before any follow-up action.
            entry.uncertain = true;
        }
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
            if failed
                && tool == "fl_snapshot"
                && signal["kind"] == "unavailable"
                && process.is_some()
                && self.tab.is_some()
                && entry.project == self.project
                && (entry.uncertain || restarted || entry.generation != self.generation)
            {
                entry.unavailable = true;
                entry.uncertain = true;
            }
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
                    entry.unavailable = false;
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
                } else if entry.unavailable {
                    LOST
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
                if pending.busy
                    || pending.project != self.project
                    || match &pending.verification {
                        Verification::Unbound => true,
                        Verification::Tab(expected) => self.tab.as_ref() != Some(expected),
                        Verification::LegacySuccess => first_seen < pending.created,
                    }
                {
                    return;
                }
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
            if !self.has_actions && !self.verification {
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
    fn unavailable() -> Result<Value, String> {
        Ok(
            json!({"isError":true,"content":[],"_meta":{(META):{"version":1,"kind":"unavailable","generation":"a0000000-0000-0000-0000-000000000000","tab":"t4"}}}),
        )
    }

    #[test]
    fn lost_tab_allows_observation_only_after_delivery() {
        let j = Journal::default();
        let open = |args: Value| j.start("a".into(), "a".into(), "fl_open", &args, 1);
        let page = json!({"url":"https://example.org/settings"});
        start(&j, "a", "fl_act", 1)
            .unwrap()
            .finish("fl_act", &mut Err("interrupted".into()));
        let read = start(&j, "a", "fl_snapshot", 1).unwrap();
        let mut receipt = read.receipt().unwrap();
        let mut lost = unavailable();
        read.finish("fl_snapshot", &mut lost);
        assert!(lost.unwrap().to_string().contains(LOST));
        assert_eq!(open(page.clone()).err(), Some(VERIFY));
        receipt.delivered();
        for args in [
            json!({"actions":[{"do":"click"}]}),
            json!({"extract":"location.reload()"}),
            json!({"snapshot":false}),
            json!({"close":true}),
            json!({"evenIfSiteOpen":true}),
            json!({"url":"javascript:submit()"}),
        ] {
            let mut request = page.clone();
            request
                .as_object_mut()
                .unwrap()
                .extend(args.as_object().unwrap().clone());
            assert_eq!(open(request).err(), Some(LOST));
        }
        for tool in ["fl_act", "fl_reopen"] {
            assert_eq!(start(&j, "a", tool, 1).err(), Some(LOST));
        }
        let mut fresh = signal("clear", 'b');
        fresh.as_mut().unwrap()["_meta"][META]["tab"] = json!("t5");
        let ticket = open(page.clone()).unwrap();
        let mut args = page;
        args["task"] = json!("switch");
        ticket.protect_verification(&mut args);
        assert!(args.get("task").is_none());
        assert_eq!(args["newTab"], true);
        ticket.finish("fl_open", &mut fresh);
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(LOST));
        let next = |tool| j.start("a".into(), "a".into(), tool, &json!({"tab":"t5"}), 1);
        assert_eq!(next("fl_act").err(), Some(VERIFY));
        next("fl_snapshot")
            .unwrap()
            .finish("fl_snapshot", &mut fresh);
        assert!(next("fl_act").is_ok());
    }

    #[test]
    fn anonymous_interruption_keeps_the_fence_until_a_new_read() {
        let j = Journal::default();
        let open = |args: Value| j.start("a".into(), "a".into(), "fl_open", &args, 1);
        let other = |tool| j.start("a".into(), "a".into(), tool, &json!({"tab":"t9"}), 1);
        let mut unrelated = signal("clear", 'b');
        unrelated.as_mut().unwrap()["_meta"][META]["tab"] = json!("t9");
        other("fl_snapshot")
            .unwrap()
            .finish("fl_snapshot", &mut unrelated);
        drop(open(json!({"actions":[{"do":"click"}]})).unwrap());
        let mut unknown = signal("clear", 'b');
        unknown.as_mut().unwrap()["_meta"][META]["tab"] = json!("t8");
        j.start(
            "a".into(),
            "a".into(),
            "fl_snapshot",
            &json!({"tab":"t8"}),
            1,
        )
        .unwrap()
        .finish("fl_snapshot", &mut unknown);
        assert_eq!(other("fl_act").err(), Some(VERIFY));
        for _ in 0..2 {
            other("fl_snapshot")
                .unwrap()
                .finish("fl_snapshot", &mut unrelated);
            assert_eq!(other("fl_act").err(), Some(VERIFY));
        }
        let page = json!({"url":"https://example.org/settings"});
        drop(open(page.clone()).unwrap());
        assert_eq!(open(json!({"actions":[{}]})).err(), Some(VERIFY));
        open(page)
            .unwrap()
            .finish("fl_open", &mut signal("clear", 'a'));
        other("fl_snapshot")
            .unwrap()
            .finish("fl_snapshot", &mut unrelated);
        assert_eq!(other("fl_act").err(), Some(VERIFY));
        assert_eq!(start(&j, "a", "fl_act", 1).err(), Some(VERIFY));
        start(&j, "a", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut signal("clear", 'a'));
        assert!(start(&j, "a", "fl_act", 1).is_ok());
    }

    #[test]
    fn a_lost_handle_cannot_clear_other_tabs_or_human_checks() {
        let j = Journal::default();
        let open = || {
            j.start(
                "a".into(),
                "a".into(),
                "fl_open",
                &json!({"url":"https://example.org"}),
                1,
            )
        };
        drop(start(&j, "a", "fl_act", 1).unwrap());
        let mut wrong = unavailable();
        wrong.as_mut().unwrap()["_meta"][META]["tab"] = json!("t5");
        for mut failure in [
            wrong,
            Err("timeout".into()),
            Ok(json!({"isError":true,"content":[{"text":"unavailable"}]})),
        ] {
            start(&j, "a", "fl_snapshot", 1)
                .unwrap()
                .finish("fl_snapshot", &mut failure);
            assert_eq!(open().err(), Some(VERIFY));
        }
        start(&j, "a", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut unavailable());
        drop(
            j.start("a".into(), "a".into(), "fl_act", &json!({"tab":"t5"}), 1)
                .unwrap(),
        );
        assert_eq!(open().err(), Some(VERIFY));
        start(&j, "b", "fl_act", 1)
            .unwrap()
            .finish("fl_act", &mut signal("3ds", 'a'));
        start(&j, "b", "fl_snapshot", 1)
            .unwrap()
            .finish("fl_snapshot", &mut unavailable());
        assert_eq!(
            j.start(
                "b".into(),
                "b".into(),
                "fl_open",
                &json!({"url":"https://example.org"}),
                1
            )
            .err(),
            Some(WAIT)
        );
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
