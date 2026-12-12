//! Private pending-call handles for calls that exceed `MCPHUB_ANSWER_BEFORE_MS`.
//!
//! Direct port of `client/index.js` lines 2395-2472: prevents clients with a 60s hard timeout
//! (such as Claude Desktop) from killing slow tool calls, letting the call continue in the
//! background while returning a handle readable via `mcphub_call server "mcphub", tool "call_result"`.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, MutexGuard, Notify};

const PENDING_CALL_LIMIT: usize = 20;
const KEEP_FINISHED: Duration = Duration::from_secs(30 * 60);

struct PendingEntry {
    name: String,
    started_at: Instant,
    finished_at: std::sync::OnceLock<Instant>,
    outcome: Mutex<Option<Value>>,
    done: Notify,
}

impl PendingEntry {
    fn expired(&self) -> bool {
        self.finished_at
            .get()
            .is_some_and(|time| time.elapsed() >= KEEP_FINISHED)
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
    entries: Mutex<VecDeque<(String, Arc<PendingEntry>)>>,
    seed: [u8; 32],
    counter: std::sync::atomic::AtomicU64,
}

impl PendingCallStore {
    pub fn new(answer_before_ms: u64) -> Result<Self, String> {
        let mut seed = [0; 32];
        getrandom::fill(&mut seed).map_err(|err| format!("Cannot protect pending calls: {err}"))?;
        Ok(Self {
            answer_before: Duration::from_millis(answer_before_ms),
            entries: Mutex::new(VecDeque::new()),
            seed,
            counter: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// True while a slow call kept under a `cN` handle is still running (a
    /// relaunch onto a new binary waits for it).
    #[cfg(unix)]
    pub fn has_running(&self) -> bool {
        let Ok(entries) = self.entries.try_lock() else {
            return true;
        };
        entries
            .iter()
            .any(|(_, entry)| entry.finished_at.get().is_none())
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
            let mut guard = self.entries.lock().await;
            guard.retain(|(_, entry)| !entry.expired());
            guard
                .iter()
                .find(|(id, _)| Some(id.as_str()) == handle)
                .map(|(_, entry)| entry.clone())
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
            if let Some(pos) = guard
                .iter()
                .position(|(_, other)| Arc::ptr_eq(other, &entry))
            {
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
        pending_notice(handle_display, &entry.name, entry.started_at)
    }

    fn spawn_tracked<F>(&self, name: String, work: F, started_at: Instant) -> Arc<PendingEntry>
    where
        F: Future<Output = Value> + Send + 'static,
    {
        let entry = Arc::new(PendingEntry {
            finished_at: std::sync::OnceLock::new(),
            name,
            started_at,
            outcome: Mutex::new(None),
            done: Notify::new(),
        });
        let bg = entry.clone();
        tokio::spawn(async move {
            let value = work.await;
            *bg.outcome.lock().await = Some(value);
            let _ = bg.finished_at.set(Instant::now());
            bg.done.notify_waiters();
        });
        entry
    }

    async fn register(&self, entry: Arc<PendingEntry>) -> String {
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let digest = Sha256::new()
            .chain_update(self.seed)
            .chain_update(n.to_le_bytes())
            .finalize();
        let nonce = u128::from_le_bytes(digest[..16].try_into().expect("SHA-256 prefix"));
        let handle = format!("c{nonce:039}");
        let mut guard = self.entries.lock().await;
        guard.retain(|(_, stored)| !stored.expired());
        // Only evict finished unread calls when over limit; running calls keep their handles.
        let mut idx = 0usize;
        while guard.len() >= PENDING_CALL_LIMIT && idx < guard.len() {
            if guard[idx].1.finished_at.get().is_some() {
                guard.remove(idx);
            } else {
                idx += 1;
            }
        }
        guard.push_back((handle.clone(), entry));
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
        let store = PendingCallStore::new(5_000).unwrap();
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
        let store = PendingCallStore::new(100).unwrap();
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
        assert_eq!(handle.len(), 40);
        assert_eq!(store.read_pending(Some("c1")).await["isError"], true);
        let other = PendingCallStore::new(100).unwrap();
        assert_eq!(other.read_pending(Some(&handle)).await["isError"], true);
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
