//! Execution after authorization. The caller owns transport-specific errors,
//! audit and job handles. A timeout transfers ownership, it never retries.
use crate::response_cache::ResponseCache;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::{JoinError, JoinHandle};

pub enum Delivery<T> {
    Ready(Result<T, JoinError>),
    Deferred(JoinHandle<T>),
}

/// Invalidate both sides of a mutation: a read made while the write is
/// in progress must not survive its completion.
pub struct WriteFence {
    cache: Arc<ResponseCache>,
    instance: String,
}

impl WriteFence {
    pub fn begin(cache: Arc<ResponseCache>, instance: String) -> Self {
        cache.invalidate_server(&instance);
        Self { cache, instance }
    }
}

impl Drop for WriteFence {
    fn drop(&mut self) {
        self.cache.invalidate_server(&self.instance);
    }
}

/// The supervisor survives a disconnected requester and observes even a
/// panicking child. Only the join handle ever owns the completed response.
pub async fn execute<T, F, Complete, Final>(
    call: F,
    fence: Option<WriteFence>,
    defer_after: Option<Duration>,
    complete: Complete,
) -> Delivery<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
    Complete: FnOnce(Result<T, JoinError>, Duration) -> Final + Send + 'static,
    Final: Future<Output = T> + Send + 'static,
{
    let started = Instant::now();
    let child = tokio::spawn(call);
    let mut tracked = tokio::spawn(async move {
        let joined = child.await;
        let elapsed = started.elapsed();
        drop(fence);
        complete(joined, elapsed).await
    });
    match defer_after {
        None => Delivery::Ready(tracked.await),
        Some(limit) => match tokio::time::timeout(limit, &mut tracked).await {
            Ok(result) => Delivery::Ready(result),
            Err(_) => Delivery::Deferred(tracked),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test(start_paused = true)]
    async fn deferred_response_is_moved_once_and_fenced_per_instance() {
        let cache = Arc::new(ResponseCache::new());
        let fence = WriteFence::begin(cache.clone(), "files@a".into());
        assert_eq!(cache.generation("files@a"), 1);
        let (send, receive) = oneshot::channel::<String>();
        let delivery = execute(
            async move { receive.await.unwrap() },
            Some(fence),
            Some(Duration::from_secs(1)),
            |joined, _| async move { joined.unwrap() },
        )
        .await;
        let Delivery::Deferred(pending) = delivery else {
            panic!("premature response")
        };
        let payload = "a".repeat(1 << 20);
        let address = payload.as_ptr() as usize;
        send.send(payload).unwrap();
        let received = pending.await.unwrap();
        assert_eq!(address, received.as_ptr() as usize);
        assert_eq!(cache.generation("files@a"), 2);
        assert_eq!(cache.generation("files@b"), 0);
    }

    #[tokio::test]
    async fn disconnect_does_not_cancel_completion() {
        let (started, ready) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let (done, completion) = oneshot::channel();
        let request = tokio::spawn(execute(
            async move {
                started.send(()).unwrap();
                wait.await.unwrap()
            },
            None,
            None,
            move |joined, _| async move {
                joined.unwrap();
                done.send(()).unwrap()
            },
        ));
        ready.await.unwrap();
        request.abort();
        assert!(request.await.is_err());
        release.send(()).unwrap();
        completion.await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_child_is_observed_by_the_finalizer() {
        let delivery = execute(
            async { panic!("child stopped") },
            None,
            None,
            |joined, _| async move { joined.unwrap_err().is_panic() },
        )
        .await;
        assert!(matches!(delivery, Delivery::Ready(Ok(true))));
    }
}
