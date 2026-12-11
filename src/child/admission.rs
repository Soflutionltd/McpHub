//! Optional fair queues. Enter narrow queues first so a busy caller cannot
//! occupy every permit while waiting for its own quota. No permit is held
//! while waiting for another server, and cancellation drops every permit.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Hash, PartialEq, Eq)]
enum Lane {
    Server(String),
    Account(String),
    Session(String, String),
}

#[derive(Default)]
pub(super) struct Queues(Mutex<HashMap<Lane, Weak<Semaphore>>>);

impl Queues {
    pub(super) fn configured() -> Option<Self> {
        (std::env::var("MCPHUB_FAIR_CALLS").as_deref() == Ok("1")).then(Self::default)
    }

    fn lane(&self, key: Lane, limit: usize) -> Arc<Semaphore> {
        let mut lanes = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(live) = lanes.get(&key).and_then(Weak::upgrade) {
            return live;
        }
        if lanes.len() >= 128 {
            lanes.retain(|_, lane| lane.strong_count() != 0);
        }
        let lane = Arc::new(Semaphore::new(limit));
        lanes.insert(key, Arc::downgrade(&lane));
        lane
    }

    pub(super) async fn acquire(
        &self,
        instance: &str,
        session: Option<&str>,
    ) -> [OwnedSemaphorePermit; 3] {
        let account = super::base_server(instance);
        let server = super::pin_key(instance);
        // Calls with no stable id share a single lane rather than escaping it.
        let caller = Lane::Session(account.to_owned(), session.unwrap_or_default().to_owned());
        let per_session = self
            .lane(caller, 4)
            .acquire_owned()
            .await
            .expect("lane never closed");
        let per_account = self
            .lane(Lane::Account(account.into()), 8)
            .acquire_owned()
            .await
            .expect("lane never closed");
        let per_server = self
            .lane(Lane::Server(server.into()), 16)
            .acquire_owned()
            .await
            .expect("lane never closed");
        [per_session, per_account, per_server]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;

    #[tokio::test]
    async fn saturation_is_local_and_a_cancelled_waiter_releases_every_slot() {
        let queues = Queues::default();
        let mut holds = Vec::new();
        for session in ["a", "b"] {
            for _ in 0..4 {
                holds.push(queues.acquire("docs@demo", Some(session)).await);
            }
        }
        {
            let blocked = queues.acquire("docs@demo#root", Some("a"));
            tokio::pin!(blocked);
            assert!(matches!(futures_util::poll!(&mut blocked), Poll::Pending));
            let other_session = queues.acquire("docs@demo", Some("c"));
            tokio::pin!(other_session);
            assert!(matches!(
                futures_util::poll!(&mut other_session),
                Poll::Pending
            ));
            assert!(
                futures_util::poll!(Box::pin(queues.acquire("docs@other", Some("a")))).is_ready()
            );
            assert!(
                futures_util::poll!(Box::pin(queues.acquire("other@demo", Some("a")))).is_ready()
            );
        }
        holds.pop();
        assert!(futures_util::poll!(Box::pin(queues.acquire("docs@demo", Some("c")))).is_ready());
    }
}
