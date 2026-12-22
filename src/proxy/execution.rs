//! Common post-authorization path. Discovery (including HTTP, batch and
//! Code Mode) and passthrough keep their own wire formats and permissions.
use super::shared_reads::{ReadKey, Reader};
use super::{
    audit_error, audit_status, call_agent, joined_result, remote_client_label, AuditEntry,
    ProxyServer, CALL_TENANT,
};
use mcphub_core::execution::{execute, Delivery, WriteFence};
use serde_json::Value;
use std::time::{Duration, Instant};

pub(super) enum Presentation {
    Discover {
        form_policy: Option<Value>,
        login: Option<Value>,
        untrusted: bool,
        defer_after: u64,
        project_digest: Option<[u8; 32]>,
    },
    Passthrough,
}

pub(super) enum ToolReply {
    Complete(Result<Value, String>),
    Deferred(Value),
}

impl ProxyServer {
    pub(super) async fn execute_authorized(
        &self,
        process_key: &str,
        mut arguments: Value,
        mut base: AuditEntry,
        mutating: bool,
        shared_read: Option<ReadKey>,
        presentation: Presentation,
    ) -> ToolReply {
        let started = Instant::now();
        let (defer_after, untrusted, boost, project_digest, form_policy, login) = match presentation
        {
            Presentation::Discover {
                defer_after,
                untrusted,
                project_digest,
                form_policy,
                login,
            } => (
                defer_after,
                untrusted,
                true,
                project_digest,
                form_policy,
                login,
            ),
            Presentation::Passthrough => (
                0,
                false,
                false,
                None,
                crate::forms::templates(process_key, &base.tool),
                None,
            ),
        };

        // Task locals must be captured before spawning, including for callers
        // that time out or disconnect while an operation is still running.
        base.agent = call_agent();
        base.remote_client = remote_client_label();
        base.tenant = CALL_TENANT.try_with(|t| t.clone()).ok().flatten();
        let session = crate::forms::Session::capture(
            process_key,
            &base.tool,
            base.tenant.is_none() && base.remote_client.is_none(),
            form_policy,
        );
        let interactive = session.is_some();
        let timeout = (defer_after != 0 && !interactive).then(|| Duration::from_secs(defer_after));
        let choice = if boost {
            if let Some(scope) = crate::feedback::scope(
                crate::child::call_session().as_ref(),
                crate::child::call_root().as_deref(),
                base.tenant.as_deref(),
                super::current_profile().as_deref(),
                crate::feedback::THREAD.try_with(|t| *t).ok().flatten(),
            ) {
                self.metrics
                    .lock()
                    .await
                    .feedback
                    .choose(scope, &base.server, &base.tool)
            } else {
                None
            }
        } else {
            None
        };
        let server = base.server.clone();
        let tool = base.tool.clone();
        let key = process_key.to_owned();
        let name = tool.clone();
        let manager = self.child_manager.clone();
        let tracked = if server.eq_ignore_ascii_case("rocketwright") {
            if let Some(owner) = crate::child::call_session() {
                // Ownership follows the browser conversation even if the project changes.
                let scope = serde_json::json!([base.tenant, owner.id]).to_string();
                let generation = manager.generation(&key).await;
                match self
                    .navigation
                    .start(scope, owner.id, &tool, &arguments, generation)
                {
                    Ok(ticket) => {
                        ticket.protect_verification(&mut arguments);
                        Some(ticket)
                    }
                    Err(reason) => {
                        base.status = "blocked";
                        base.decision = "deny";
                        base.policy = "navigation".into();
                        self.record_audit(base).await;
                        return ToolReply::Complete(Ok(
                            serde_json::json!({"isError":true,"content":[{"type":"text","text":reason}],"_meta":{"mcphub":{"status":"blocked"}}}),
                        ));
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let mut receipt = tracked
            .as_ref()
            .and_then(crate::navigation::Ticket::receipt);
        // Register synchronously and hand ownership directly to execute's
        // detached task. Dropping the first request cannot cancel the exchange.
        let reader = self.shared_reads.join(if mutating || interactive {
            None
        } else {
            shared_read
        });
        let waiting = matches!(reader, Reader::Waiting(_));
        let caller = crate::budget::Caller {
            bindings: crate::budget::connection(),
            tenant: base.tenant.clone(),
            remote: base.remote_client.clone(),
        };
        let call = crate::child::CALL_ROOT.scope(
            crate::child::call_root(),
            crate::child::CALL_SESSION.scope(crate::child::call_session(), async move {
                reader
                    .run(crate::budget::CALLER.scope(
                        caller,
                        crate::forms::SESSION.scope(
                            session,
                            manager.call_tool_with_login(&key, &name, arguments, login),
                        ),
                    ))
                    .await
            }),
        );
        let trace = crate::call_trace::current();
        let call = crate::call_trace::scope(trace.clone(), call);
        let key = process_key.to_owned();
        let fence = mutating.then(|| WriteFence::begin(self.response_cache.clone(), key.clone()));
        let audit = self.audit.clone();
        let config = self.config.clone();
        let metrics = self.metrics.clone();
        let usage = self.usage_writer.clone();
        let mut final_entry = base.clone();
        let delivery = execute(call, fence, timeout, move |joined, elapsed| async move {
            let preparing = Instant::now();
            let mut outcome = joined_result(joined, &final_entry.server, &final_entry.tool);
            if let Some(ticket) = tracked {
                ticket.finish(&final_entry.tool, &mut outcome);
            }
            let elapsed = elapsed.as_millis() as u64;
            final_entry.status = audit_status(&outcome);
            final_entry.duration_ms = Some(elapsed);
            final_entry.error = audit_error(&outcome);
            if (interactive || crate::audit::sensitive(&final_entry)) && final_entry.error.is_some()
            {
                final_entry.error = Some(final_entry.status.to_owned());
            }
            {
                let mut metrics = metrics.lock().await;
                if !waiting && final_entry.remote_client.is_none() && final_entry.tenant.is_none() {
                    metrics.feedback.observe_call(
                        &final_entry.server,
                        &final_entry.tool,
                        final_entry.status,
                    );
                }
                if let Some(c) = choice.filter(|_| !waiting) {
                    metrics.feedback.finish(c, final_entry.error.is_none());
                }
                if waiting {
                    metrics
                        .tools
                        .entry(format!("{key}__{}", final_entry.tool))
                        .or_default()
                        .coalesced_reads += 1;
                } else if let Some(changed) = metrics.record_outcome(
                    &key,
                    &final_entry.tool,
                    elapsed,
                    final_entry.error.clone(),
                    boost,
                ) {
                    usage.schedule(&metrics.tool_calls, &changed);
                }
            }
            let settings = config.lock().await.audit.clone();
            crate::call_trace::scope(trace, async {
                crate::call_trace::elapsed(crate::call_trace::Phase::Prepare, preparing);
                audit.record(&settings, final_entry);
            })
            .await;
            outcome
        })
        .await;

        if matches!(&delivery, Delivery::Ready(_)) {
            if let Some(receipt) = receipt.as_mut() {
                receipt.delivered();
            }
        }
        match delivery {
            Delivery::Ready(joined) => ToolReply::Complete(joined_result(joined, &server, &tool)),
            Delivery::Deferred(pending) => {
                let Some(handle) = crate::jobs::register(crate::jobs::NewJob {
                    project_digest,
                    tenant: base.tenant.clone(),
                    server: server.clone(),
                    tool: tool.clone(),
                    process_key: process_key.to_owned(),
                    untrusted,
                }) else {
                    // Out of slots or entropy: wait for the original execution.
                    // Never issue a predictable handle or repeat the operation.
                    return ToolReply::Complete(joined_result(pending.await, &server, &tool));
                };
                let reply = crate::jobs::running_value(&handle, &server, &tool, defer_after);
                let script_permit = super::script::deferred_permit();
                tokio::spawn(async move {
                    crate::jobs::finish(&handle, joined_result(pending.await, &server, &tool));
                    drop(script_permit);
                });
                base.status = "deferred";
                base.duration_ms = Some(started.elapsed().as_millis() as u64);
                self.record_audit(base).await;
                ToolReply::Deferred(reply)
            }
        }
    }
}
