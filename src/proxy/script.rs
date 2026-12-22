//! One script, one pipe writer and at most eight outstanding tool calls.
//! Admit requests in wire order. Only an authorized, strictly read-only call
//! can admit its successor early. Everything else keeps the turn until it ends.
use super::{ProxyServer, CODE_RUN};
use crate::codemode::{read_line_limited, MAX_LINE};
use futures_util::{future::BoxFuture, stream::FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::sync::{atomic::AtomicUsize, Arc};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::time::{timeout_at, Instant};

const MAX_IN_FLIGHT: usize = 8;
type Reply = Result<Value, String>;

struct Step {
    slots: Arc<Semaphore>,
    permit: RefCell<Option<OwnedSemaphorePermit>>,
    next: Cell<Option<oneshot::Sender<()>>>,
}

tokio::task_local! {
    static STEP: Step;
}

pub(super) fn in_script() -> bool {
    STEP.try_with(|_| ()).is_ok()
}

/// Acquire one slot for a read or all of them for an exclusive call.
/// A confirmation can reserve the turn before entering the normal call path.
async fn reserve(count: usize) {
    let Ok(Some(slots)) =
        STEP.try_with(|step| step.permit.borrow().is_none().then(|| step.slots.clone()))
    else {
        return;
    };
    let permit = slots
        .acquire_many_owned(count as u32)
        .await
        .expect("script semaphore is private and never closed");
    STEP.with(|step| step.permit.replace(Some(permit)));
}

pub(super) async fn barrier() {
    reserve(MAX_IN_FLIGHT).await;
}

pub(super) async fn admit_read() {
    reserve(1).await;
    if let Some(next) = STEP.with(|step| step.next.take()) {
        let _ = next.send(());
    }
}

/// A job handle settles the JS promise but the server is still working.
/// Transfer its slots to the existing supervisor until the real completion.
pub(super) fn deferred_permit() -> Option<OwnedSemaphorePermit> {
    STEP.try_with(|step| step.permit.take()).ok().flatten()
}

pub(super) struct Calls<'a> {
    pending: FuturesUnordered<BoxFuture<'a, Reply>>,
    slots: Arc<Semaphore>,
    admission: Option<oneshot::Receiver<()>>,
    dialogs: Arc<AtomicUsize>,
    deadline: Instant,
    timeout_secs: u64,
}

impl<'a> Calls<'a> {
    pub(super) fn new(deadline: Instant, timeout_secs: u64) -> Self {
        Self {
            pending: FuturesUnordered::new(),
            slots: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            admission: None,
            dialogs: Arc::new(AtomicUsize::new(0)),
            deadline,
            timeout_secs,
        }
    }

    pub(super) fn push(&mut self, hub: &'a ProxyServer, id: Value, args: Value) {
        let (next, admission) = oneshot::channel();
        self.admission = Some(admission);
        let step = Step {
            slots: self.slots.clone(),
            permit: RefCell::new(None),
            next: Cell::new(Some(next)),
        };
        let deadline = self.deadline;
        let timeout_secs = self.timeout_secs;
        let dialogs = self.dialogs.clone();
        let server = args["server"].as_str().unwrap_or("?").to_owned();
        let tool = args["tool"].as_str().unwrap_or("?").to_owned();
        // Poll in the original task: dropping the run cancels queued work
        // and preserves the caller's profile, tenant, budget and session.
        self.pending.push(Box::pin(async move {
            let call = STEP.scope(step, CODE_RUN.scope(dialogs, async {
                if server.eq_ignore_ascii_case("mcphub") {
                    barrier().await;
                }
                hub.handle_execute(None, args).await
            }));
            let resp = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => return Err(format!(
                    "temps depasse ({timeout_secs} s) pendant l'appel {server}/{tool} : son issue est inconnue, ne pas le relancer sans verifier"
                )),
                response = call => response,
            };
            Ok(match (resp.result, resp.error) {
                (_, Some(err)) => json!({"id": id, "ok": false, "error": err.message}),
                (Some(res), None) if res["_mcphub"]["status"] == "confirmation_required" =>
                    json!({"id": id, "ok": false, "error": "confirmation par jeton impossible dans le code : appeler cet outil directement avec mcphub_call"}),
                (Some(res), None) if res["isError"] == true =>
                    json!({"id": id, "ok": false, "error": crate::codemode::simplify_result(&res)}),
                (Some(res), None) =>
                    json!({"id": id, "ok": true, "result": crate::codemode::simplify_result(&res)}),
                (None, None) => json!({"id": id, "ok": true, "result": null}),
            })
        }));
    }

    pub(super) async fn send(
        &mut self,
        out: &mut (impl AsyncWrite + Unpin),
        reply: Value,
    ) -> Result<(), String> {
        let line = reply.to_string() + "\n";
        timeout_at(self.deadline, async {
            out.write_all(line.as_bytes()).await?;
            out.flush().await
        })
        .await
        .map_err(|_| {
            format!(
                "temps depasse ({} s) : le programme ne lit plus les reponses",
                self.timeout_secs
            )
        })?
        .map_err(|_| "le programme s'est arrete sans resultat".to_owned())
    }

    pub(super) async fn drain(
        &mut self,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), String> {
        while let Some(reply) = self.pending.next().await {
            self.send(out, reply?).await?;
        }
        // A prior call may have returned a job handle to the script.
        let _slots = timeout_at(self.deadline, self.slots.acquire_many(MAX_IN_FLIGHT as u32))
            .await
            .map_err(|_| {
                format!(
                    "temps depasse ({} s) en attente des appels differes",
                    self.timeout_secs
                )
            })?
            .expect("script semaphore is private and never closed");
        Ok(())
    }

    pub(super) async fn next_line(
        &mut self,
        input: &mut (impl AsyncBufRead + Unpin),
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<Option<String>, String> {
        // read_line_limited owns a partial frame. Keep the same future alive
        // when an earlier reply arrives between two chunks of a large request.
        let line = read_line_limited(input, MAX_LINE);
        tokio::pin!(line);
        loop {
            let can_read = self.admission.is_none() && self.pending.len() < MAX_IN_FLIGHT;
            tokio::select! {
                biased;
                Some(reply) = self.pending.next(), if !self.pending.is_empty() => {
                    self.send(out, reply?).await?;
                }
                _ = tokio::time::sleep_until(self.deadline), if self.pending.is_empty() => {
                    return Err(format!("temps depasse ({} s)", self.timeout_secs));
                }
                _ = async {
                    if let Some(turn) = &mut self.admission {
                        // Closing the channel means the entire step completed.
                        let _ = turn.await;
                    }
                }, if self.admission.is_some() => {
                    self.admission = None;
                }
                frame = &mut line, if can_read => {
                    return frame.map_err(|err| format!("sortie du code refusee : {err}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::time::Duration;
    use tokio::io::BufReader;

    fn calls() -> Calls<'static> {
        Calls::new(Instant::now() + Duration::from_secs(5), 5)
    }

    #[tokio::test]
    async fn full_window_stops_input_until_a_reply_frees_a_slot() {
        let mut calls = calls();
        let (ready, reply) = oneshot::channel();
        calls
            .pending
            .push(Box::pin(async move { Ok(reply.await.unwrap()) }));
        for _ in 1..MAX_IN_FLIGHT {
            calls.pending.push(Box::pin(std::future::pending()));
        }
        let mut input = &b"next\n"[..];
        let mut output = Vec::new();
        let mut next = Box::pin(calls.next_line(&mut input, &mut output));
        assert!(next.as_mut().now_or_never().is_none());
        ready.send(json!(42)).unwrap();
        assert_eq!(next.await.unwrap().as_deref(), Some("next"));
        assert_eq!(output, b"42\n");
        assert_eq!(calls.pending.len(), MAX_IN_FLIGHT - 1);
    }

    #[tokio::test]
    async fn response_between_chunks_preserves_the_partial_request() {
        let mut calls = calls();
        let (ready, reply) = oneshot::channel();
        calls
            .pending
            .push(Box::pin(async move { Ok(reply.await.unwrap()) }));
        let (mut writer, reader) = tokio::io::duplex(128);
        let mut input = BufReader::new(reader);
        let mut output = Vec::new();
        let mut next = Box::pin(calls.next_line(&mut input, &mut output));
        writer.write_all(b"first").await.unwrap();
        assert!(next.as_mut().now_or_never().is_none());
        ready.send(json!(17)).unwrap();
        assert!(next.as_mut().now_or_never().is_none());
        writer.write_all(b"second\n").await.unwrap();
        assert_eq!(next.await.unwrap().as_deref(), Some("firstsecond"));
        assert_eq!(output, b"17\n");
    }
}
