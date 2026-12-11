//! Additional cleanup only after the normal idle pass, only on a known pressure signal.
//! Warning: reclaim one local pool idle for over 90 s. Critical: up to two after 30 s.
//! Reconsider on the next cleanup tick instead of emptying the daemon in one sweep.
//! Calls buy a bounded grace period for frequent tools, never extending an idle timeout.

use super::{now_ms, pin_key, ChildManager, Ordering, ServerPool};
use crate::resources::{rss_by_group_kb, MemoryPressure};
use std::cmp::Reverse;
use std::time::Duration;

impl ServerPool {
    /// One atomic update per tool call. Credit drains with elapsed time, even if no
    /// cleanup runs. Bursts earn at most five minutes, not permanent immunity.
    pub(super) fn note_tool_use(&self, now: u64) {
        const CREDIT_MS: u64 = 30_000;
        const CAP_MS: u64 = 300_000;
        self.hot_until_ms
            .update(Ordering::Relaxed, Ordering::Relaxed, |until| {
                (until.max(now) + CREDIT_MS).min(now + CAP_MS)
            });
    }

    fn cold(&self, min_idle: Duration) -> bool {
        self.idle_timeout.is_none()
            && self.process_groups().next().is_some()
            && self.idle_for() > min_idle
            && self.hot_until_ms.load(Ordering::Relaxed) <= now_ms()
            && !self.busy()
            // A server offering session cleanup may be holding resources even when
            // the caller has no session ID or the tracking set reached its bound.
            && !self.procs.iter().any(|p| p.session_events.load(Ordering::SeqCst))
    }
}

impl ChildManager {
    pub(super) async fn reap_under_pressure(&self, pressure: MemoryPressure) {
        let (seconds, limit) = match pressure {
            MemoryPressure::Warning => (90, 1),
            MemoryPressure::Critical => (30, 2),
        };
        self.trim_cold(Duration::from_secs(seconds), limit).await;
    }

    pub(super) async fn trim_cold(&self, min_idle: Duration, limit: usize) {
        let candidates: Vec<_> = self
            .snapshot()
            .await
            .into_iter()
            .filter(|(name, pool)| {
                pool.cold(min_idle)
                    && self.kept_alive(name, pool).is_none()
                    && !self.kept_warm(pin_key(name))
            })
            .collect();
        if candidates.is_empty() {
            return;
        }
        // One numeric ps snapshot, outside the pool lock. Failure or missing RSS
        // means no early stop, never an estimate or a blind fallback.
        let pids: Vec<_> = candidates
            .iter()
            .flat_map(|(_, pool)| pool.process_groups())
            .collect();
        let rss = match rss_by_group_kb(&pids).await {
            Ok(rss) => rss,
            Err(error) => {
                eprintln!("[McpHub][WARN] Skipping memory pressure cleanup: {error}");
                return;
            }
        };
        let mut ranked = Vec::new();
        for (name, pool) in candidates {
            let kb: u64 = pool.process_groups().filter_map(|pid| rss.get(&pid)).sum();
            if kb > 0 {
                ranked.push((kb, pool.idle_for(), name, pool));
            }
        }
        ranked.sort_unstable_by_key(|(kb, idle, ..)| Reverse((*kb, *idle)));
        let mut stopped = 0;
        for (kb, _, name, pool) in ranked {
            if pool.cold(min_idle)
                && !self.kept_warm(pin_key(&name))
                && self.remove_if_idle(&name, &pool, min_idle).await
            {
                pool.kill_now().await;
                eprintln!(
                    "[McpHub][INFO] Memory pressure: stopped idle server {name} ({kb} KiB RSS)"
                );
                stopped += 1;
                if stopped == limit {
                    break;
                }
            }
        }
    }
}
