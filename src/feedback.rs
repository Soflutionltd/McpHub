//! Short-lived tie breakers. No raw search, session or project data leaves this process.
use serde_json::{json, Value};
use std::{
    collections::{hash_map::DefaultHasher, VecDeque},
    hash::{Hash, Hasher},
    path::Path,
    time::{Duration, Instant},
};

pub fn key(value: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}
tokio::task_local! {pub static THREAD:Option<u64>;}
pub fn thread(args: &Value) -> Option<u64> {
    args.get("_mcphub_context")?
        .get("feedback_thread")?
        .as_u64()
}
pub fn scope(
    session: Option<&crate::child::CallSession>,
    root: Option<&Path>,
    tenant: Option<&str>,
    profile: Option<&str>,
    thread: Option<u64>,
) -> Option<u64> {
    let s = session?;
    if s.id.is_empty() {
        return None;
    }
    Some(key((&s.id, &s.client, root?, tenant, profile, thread)))
}
#[derive(Debug, Clone)]
struct Offer {
    scope: u64,
    query: u64,
    at: Instant,
    tools: Vec<u64>,
}
#[derive(Debug, Clone, Copy)]
pub struct Choice(u64, u64, u64);
#[derive(Debug, Clone, Default)]
pub struct Feedback {
    offers: VecDeque<Offer>,
    outcomes: VecDeque<(Instant, Choice, bool)>,
    samples: [VecDeque<(u64, u64, bool)>; 2],
}
const WINDOW: usize = 32;
impl Feedback {
    pub fn offer(&mut self, scope: u64, query: u64, rows: &[Value]) {
        self.offers.retain(|o| o.scope != scope);
        if self.offers.len() >= 128 {
            self.offers.pop_front();
        }
        let tools = rows
            .iter()
            .filter_map(|v| Some(key((v["server"].as_str()?, v["tool"].as_str()?))))
            .take(50)
            .collect();
        self.offers.push_back(Offer {
            scope,
            query,
            at: Instant::now(),
            tools,
        });
    }
    pub fn choose(&mut self, scope: u64, server: &str, tool: &str) -> Option<Choice> {
        let i = self.offers.iter().position(|o| o.scope == scope)?;
        let o = self.offers.remove(i)?;
        let id = key((server, tool));
        (o.at.elapsed() < Duration::from_secs(90) && o.tools.contains(&id))
            .then_some(Choice(scope, o.query, id))
    }
    pub fn finish(&mut self, c: Choice, ok: bool) {
        if self.outcomes.len() >= 256 {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back((Instant::now(), c, ok))
    }
    pub fn preferences(&self, scope: u64, query: u64) -> std::collections::HashMap<u64, i16> {
        let mut scores = std::collections::HashMap::new();
        for (_, Choice(s, q, t), ok) in self
            .outcomes
            .iter()
            .rev()
            .take_while(|(at, _, _)| at.elapsed() < Duration::from_secs(1800))
        {
            if (*s, *q) == (scope, query) {
                *scores.entry(*t).or_default() += if *ok { 1 } else { -1 };
            }
        }
        scores
    }
    pub fn sample(&mut self, expanded: bool, us: u64, bytes: usize, empty: bool) {
        let q = &mut self.samples[expanded as usize];
        if q.len() >= 2 * WINDOW {
            q.pop_front();
        }
        q.push_back((us, bytes.div_ceil(4) as u64, empty));
    }
    pub fn report(&self) -> Value {
        let mut rows = Vec::new();
        for (i, q) in self.samples.iter().enumerate() {
            let stats = |skip| {
                let mut times = Vec::new();
                let mut tokens = 0;
                let mut empty = 0;
                for &(us, t, e) in q.iter().rev().skip(skip).take(WINDOW) {
                    times.push(us);
                    tokens += t;
                    empty += usize::from(e);
                }
                times.sort_unstable();
                (
                    times.get(times.len() / 2).copied().unwrap_or_default(),
                    tokens / times.len().max(1) as u64,
                    empty,
                )
            };
            let (us, t, e) = stats(0);
            let (pu, pt, pe) = stats(WINDOW);
            let mut alerts = Vec::new();
            if q.len() == WINDOW * 2 {
                if us > pu * 3 / 2 + 1000 {
                    alerts.push("latency")
                }
                if t > pt * 5 / 4 + 100 {
                    alerts.push("tokens")
                }
                if e >= pe + 5 {
                    alerts.push("empty")
                }
            }
            rows.push(json!({
                "expanded":i==1,"n":q.len(),"medianUs":us,"tokens":t,
                "empty":e,"previous":[pu,pt,pe],"alerts":alerts
            }));
        }
        Value::Array(rows)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_first_matching_call_learns() {
        let mut f = Feedback::default();
        let rows = [json!({"server":"x","tool":"a"})];
        f.offer(1, 2, &rows);
        assert!(f.choose(3, "x", "a").is_none());
        let c = f.choose(1, "x", "a").unwrap();
        assert!(f.choose(1, "x", "a").is_none());
        f.finish(c, false);
        assert_eq!(f.preferences(1, 2)[&key(("x", "a"))], -1);
        assert!(f.preferences(1, 3).is_empty());
        assert!(f.preferences(3, 2).is_empty());
        f.finish(c, true);
        assert_eq!(f.preferences(1, 2)[&key(("x", "a"))], 0);
        f.offer(1, 2, &rows);
        f.offers[0].at -= Duration::from_secs(91);
        assert!(f.choose(1, "x", "a").is_none());
    }
    #[test]
    fn scope_isolation() {
        let session = crate::child::CallSession {
            id: "window".into(),
            client: Some("cursor".into()),
        };
        let scoped = |path: &str, id| scope(Some(&session), Some(Path::new(path)), None, None, id);
        assert_ne!(scoped("/a", Some(1)), scoped("/a", Some(2)));
        assert_ne!(scoped("/a", Some(1)), scoped("/b", Some(1)));
        assert_ne!(scoped("/a", None), scoped("/a", Some(1)));
    }
    #[test]
    fn separate_windows() {
        let mut f = Feedback::default();
        for _ in 0..32 {
            f.sample(false, 50, 16, false)
        }
        for _ in 0..32 {
            f.sample(false, 3000, 1000, true)
        }
        assert_eq!(
            f.report()[0]["alerts"],
            json!(["latency", "tokens", "empty"])
        );
        assert_eq!(f.report()[1]["n"], 0);
    }
}
