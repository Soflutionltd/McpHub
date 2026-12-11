//! Pending-call handle tracker (`c1`, `c2`, ...) for calls that exceed `MCPHUB_ANSWER_BEFORE_MS`.
//!
//! Direct port of `client/index.js` lines 2395-2472: prevents clients with a 60s hard timeout
//! (such as Claude Desktop) from killing slow tool calls, letting the call continue in the
//! background while returning a handle readable via `mcphub_call server "mcphub", tool "call_result"`.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{Mutex, MutexGuard, Notify};

const PENDING_CALL_LIMIT: usize = 20;

struct PendingEntry {
    handle: String,
    name: String,
    started_at: Instant,
    outcome: Mutex<Option<Value>>,
    done: Notify,
}

impl PendingEntry {
    async fn is_finished(&self) -> bool {
        self.outcome.lock().await.is_some()
    }

    async fn wait_for(&self, timeout: Duration) -> MutexGuard<'_, Option<Value>> {
        let notified = self.done.notified();
        let outcome = self.outcome.lock().await;
        if outcome.is_some() {
            return outcome;
        }
        drop(outcome);
        let _ = tokio::time::timeout(timeout, notified).await;
        self.outcome.lock().await
    }
}

/// Manages background slow tool calls and their `cN` handles.
pub struct PendingCallStore {
    answer_before: Duration,
    entries: Mutex<VecDeque<Arc<PendingEntry>>>,
    counter: std::sync::atomic::AtomicU64,
}

impl PendingCallStore {
    pub fn new(answer_before_ms: u64) -> Self {
        Self {
            answer_before: Duration::from_millis(answer_before_ms),
            entries: Mutex::new(VecDeque::new()),
            counter: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// True while a slow call kept under a `cN` handle is still running (a
    /// relaunch onto a new binary waits for it).
    pub fn has_running(&self) -> bool {
        let Ok(entries) = self.entries.try_lock() else { return true };
        entries.iter().any(|entry| entry.outcome.try_lock().map_or(true, |outcome| outcome.is_none()))
    }

    pub fn batch_call_before(&self) -> Duration {
        let ms = ((self.answer_before.as_millis() as f64) * 0.8).round() as u64;
        Duration::from_millis(ms.max(50))
    }

    /// Runs `work` to completion in the background; if it finishes within `answer_before`, returns
    /// its result immediately, otherwise stores a `cN` handle and returns a `pending` notice.
    pub async fn answer_in_time<F>(&self, name: String, work: F) -> Value
    where
        F: Future<Output = Value> + Send + 'static,
    {
        let entry = self.spawn_tracked(name, work, Instant::now());
        // Before registration there is no other reader, so transfer the response directly.
        if let Some(val) = entry.wait_for(self.answer_before).await.take() {
            return val;
        }
        let handle = self.register(entry.clone()).await;
        pending_notice(&handle, &entry.name, entry.started_at)
    }

    /// Registers an already-spawned slow call (used by `mcphub_batch` for individual slow calls).
    pub async fn keep_slow_call<F>(
        &self,
        name: String,
        work: F,
        started_at: Instant,
    ) -> (String, String)
    where
        F: Future<Output = Value> + Send + 'static,
    {
        let entry = self.spawn_tracked(name.clone(), work, started_at);
        let handle = self.register(entry).await;
        let msg = pending_message(&handle, &name, started_at);
        (handle, msg)
    }

    /// Waits up to `0.8 * answer_before` for a pending call handle to settle.
    pub async fn read_pending(&self, handle: Option<&str>) -> Value {
        let handle_display = handle.unwrap_or("undefined");
        let entry = {
            let guard = self.entries.lock().await;
            handle.and_then(|h| guard.iter().find(|e| e.handle == h).cloned())
        };
        let Some(entry) = entry else {
            return super::shaping::text_result(
                format!(
                    "No pending call for handle \"{handle_display}\": its result was already read, or this McpHub client restarted since. Check the effect of the call before running it again."
                ),
                true,
            );
        };
        let finished = entry.wait_for(self.batch_call_before()).await.is_some();
        if finished {
            let mut guard = self.entries.lock().await;
            if let Some(pos) = guard.iter().position(|e| e.handle == entry.handle) {
                guard.remove(pos);
            }
            drop(guard);
            // Readers already waiting for this same handle must still receive their copy.
            let outcome = match Arc::try_unwrap(entry) {
                Ok(owned) => owned.outcome.into_inner(),
                Err(shared) => shared.outcome.lock().await.clone(),
            };
            return outcome.expect("finished pending call");
        }
        pending_notice(&entry.handle, &entry.name, entry.started_at)
    }

    fn spawn_tracked<F>(&self, name: String, work: F, started_at: Instant) -> Arc<PendingEntry>
    where
        F: Future<Output = Value> + Send + 'static,
    {
        let entry = Arc::new(PendingEntry {
            handle: String::new(),
            name,
            started_at,
            outcome: Mutex::new(None),
            done: Notify::new(),
        });
        let bg = entry.clone();
        tokio::spawn(async move {
            let value = work.await;
            *bg.outcome.lock().await = Some(value);
            bg.done.notify_waiters();
        });
        entry
    }

    async fn register(&self, entry: Arc<PendingEntry>) -> String {
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let handle = format!("c{n}");
        let stored = Arc::new(PendingEntry {
            handle: handle.clone(),
            name: entry.name.clone(),
            started_at: entry.started_at,
            outcome: Mutex::new(entry.outcome.lock().await.take()),
            done: Notify::new(),
        });
        // Forward completion from `entry` to `stored` if not already settled.
        if stored.outcome.lock().await.is_none() {
            let src = entry.clone();
            let dst = stored.clone();
            tokio::spawn(async move {
                loop {
                    let notified = src.done.notified();
                    if let Some(val) = src.outcome.lock().await.take() {
                        *dst.outcome.lock().await = Some(val);
                        dst.done.notify_waiters();
                        return;
                    }
                    notified.await;
                }
            });
        }

        let mut guard = self.entries.lock().await;
        guard.push_back(stored);
        // Only evict finished unread calls when over limit; running calls keep their handles.
        let mut idx = 0usize;
        while guard.len() > PENDING_CALL_LIMIT && idx < guard.len() {
            if guard[idx].is_finished().await {
                guard.remove(idx);
            } else {
                idx += 1;
            }
        }
        handle
    }
}

pub fn pending_message(handle: &str, name: &str, started_at: Instant) -> String {
    let seconds = started_at.elapsed().as_secs_f64().round() as u64;
    format!(
        "Still running after {seconds} s: {name} continues in the background. Do not call it again, it may already have had its effect. Get its result with mcphub_call server \"mcphub\", tool \"call_result\", arguments {{\"handle\":\"{handle}\"}}."
    )
}

pub fn pending_notice(handle: &str, name: &str, started_at: Instant) -> Value {
    json!({
        "content": [{ "type": "text", "text": pending_message(handle, name, started_at) }],
        "_meta": { "mcphub": { "status": "pending", "handle": handle } }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fast_response_transfers_the_original_content() {
        let store = PendingCallStore::new(5_000);
        let response = super::super::shaping::text_result("large".repeat(20_000), false);
        let original = response["content"][0]["text"].as_str().unwrap().as_ptr();
        let delivered = store
            .answer_in_time("call".into(), async move { response })
            .await;
        let text = delivered["content"][0]["text"].as_str().unwrap();
        assert_eq!(text.len(), 100_000);
        assert_eq!(text.as_ptr(), original);
    }

    #[tokio::test]
    async fn slow_call_returns_pending_handle_then_delivers_once() {
        let store = PendingCallStore::new(100);
        let notice = store
            .answer_in_time("mcphub_call".to_string(), async {
                tokio::time::sleep(Duration::from_millis(160)).await;
                super::super::shaping::text_result("finally done", false)
            })
            .await;
        assert_eq!(notice["_meta"]["mcphub"]["status"], json!("pending"));
        let handle = notice["_meta"]["mcphub"]["handle"]
            .as_str()
            .unwrap()
            .to_string();

        // Wait until settled, then read via call_result.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let result = store.read_pending(Some(&handle)).await;
        assert_eq!(result["content"][0]["text"], json!("finally done"));

        // Reading a second time reports unknown handle.
        let again = store.read_pending(Some(&handle)).await;
        assert_eq!(again["isError"], json!(true));
        assert!(again["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("No pending call for handle"));
    }
}
