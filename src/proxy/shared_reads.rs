//! Only the raw child exchange is shared. Each authorized reader still owns
//! an execution supervisor, timeout, audit entry and response presentation.
use super::{call_agent, current_profile, remote_client_label, AuditEntry, ToolDef, CALL_TENANT};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

type Outcome = Result<Value, String>;
type Sender = broadcast::Sender<Arc<Outcome>>;

impl super::ProxyServer {
    pub(super) async fn stateless_instance(&self, server: &str, instance: &str) -> bool {
        {
            let config = self.config.lock().await;
            // An explicit idle timeout can mask a live state notification.
            if super::controls_computer(server, &config.controls_computer)
                || config
                    .servers
                    .get(server)
                    .is_none_or(|s| s.idle_timeout.is_some())
            {
                return false;
            }
        }
        // Fail closed for unobservable instances, active sessions, stateful
        // processes and preloaded servers whose keep-alive masks their state.
        self.child_manager.is_running(instance).await
            && self
                .child_manager
                .kept_alive_reason(instance)
                .await
                .is_none()
    }
}

/// The opt-in is a local assertion that the tool is stateless. A contradictory
/// live declaration or a write-like name always takes precedence.
pub(super) fn safe_read(tool: &str, live: &ToolDef) -> bool {
    crate::toolguard::strictly_read_only(tool, Some(live))
        && live.annotations.as_ref().is_some_and(|annotations| {
            annotations
                .get("destructiveHint")
                .is_none_or(|v| v == false)
                && annotations.get("idempotentHint").is_none_or(|v| v == true)
        })
}

/// Use the same isolation boundary for a finished response and an active read.
/// The envelope prevents user arguments from impersonating a scoped request.
pub(super) fn scoped_args(base: &AuditEntry, arguments: &Value, media: &str) -> Value {
    json!({
        "request": super::cache_args(arguments),
        "hasRoot": crate::child::call_root().is_some(),
        "tenant": CALL_TENANT.try_with(Clone::clone).ok().flatten(),
        "profile": current_profile(),
        "decision": base.decision,
        "policy": base.policy,
        "remote": remote_client_label(),
        "budget":crate::budget::connection().as_ref(),
        "agent": call_agent(),
        "session": crate::child::call_session().map(|session| session.to_json()),
        "media": media,
    })
}

#[derive(Eq, PartialEq, Hash)]
pub(super) struct ReadKey {
    instance: String,
    tool: String,
    scoped_args: String,
    epoch: u64,
    generation: u64,
}

impl ReadKey {
    pub(super) fn new(
        instance: &str,
        tool: &str,
        scoped_args: &Value,
        epoch: u64,
        generation: u64,
    ) -> Self {
        Self {
            instance: instance.to_owned(),
            tool: tool.to_owned(),
            scoped_args: crate::util::canonical_json(scoped_args),
            epoch,
            generation,
        }
    }
}

#[derive(Default)]
pub(super) struct SharedReads(Mutex<HashMap<Arc<ReadKey>, Sender>>);

pub(super) enum Reader {
    Independent,
    First(Registration, Sender),
    Waiting(broadcast::Receiver<Arc<Outcome>>),
}

pub(super) struct Registration {
    reads: Arc<SharedReads>,
    key: Arc<ReadKey>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        // Also runs on unwind: closing the last sender wakes every waiter.
        self.reads
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl SharedReads {
    pub(super) fn join(self: &Arc<Self>, key: Option<ReadKey>) -> Reader {
        let Some(key) = key else {
            return Reader::Independent;
        };
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sender) = active.get(&key) {
            return Reader::Waiting(sender.subscribe());
        }
        let key = Arc::new(key);
        let (sender, _) = broadcast::channel(1);
        active.insert(key.clone(), sender.clone());
        Reader::First(
            Registration {
                reads: self.clone(),
                key,
            },
            sender,
        )
    }
}

impl Reader {
    pub(super) async fn run(self, call: impl Future<Output = Outcome>) -> Outcome {
        match self {
            Self::Independent => call.await,
            Self::First(registration, sender) => {
                let outcome = call.await;
                // Stop admitting readers before publishing, including on errors.
                drop(registration);
                if sender.receiver_count() == 0 {
                    return outcome;
                }
                let outcome = Arc::new(outcome);
                let _ = sender.send(outcome.clone());
                drop(sender);
                Arc::unwrap_or_clone(outcome)
            }
            Self::Waiting(mut receiver) => {
                drop(call);
                receiver
                    .recv()
                    .await
                    .map(Arc::unwrap_or_clone)
                    .map_err(|_| {
                        format!(
                            "{} lecture partagee interrompue",
                            crate::child::UNKNOWN_OUTCOME
                        )
                    })?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{REMOTE_CLIENT, REQUEST_PROFILE};

    #[test]
    fn live_read_only_declaration_and_safe_name_are_required() {
        let eligible = |name: &str, annotations| {
            safe_read(
                name,
                &ToolDef {
                    name: name.into(),
                    annotations: Some(annotations),
                    ..Default::default()
                },
            )
        };
        assert!(eligible("get_page", json!({"readOnlyHint": true})));
        assert!(!eligible("get_page", json!({})));
        assert!(!eligible("get_page", json!({"readOnlyHint": false})));
        assert!(!eligible(
            "get_page",
            json!({"readOnlyHint": true, "destructiveHint": true})
        ));
        assert!(!eligible(
            "get_page",
            json!({"readOnlyHint": true, "idempotentHint": false})
        ));
        assert!(!eligible("get_then_send", json!({"readOnlyHint": true})));
    }

    #[tokio::test]
    async fn matching_arguments_never_bridge_accounts_projects_or_rights() {
        let reads = Arc::new(SharedReads::default());
        let join = |instance, epoch, args: Value, policy: &str| {
            let base = AuditEntry {
                decision: "allow",
                policy: policy.into(),
                ..Default::default()
            };
            let scoped = scoped_args(&base, &args, "safe");
            reads.join(Some(ReadKey::new(instance, "get_page", &scoped, epoch, 0)))
        };
        let same = || join("docs", 1, json!({"filter": {"a":1,"b":2}}), "default");
        let first = same();
        assert!(matches!(first, Reader::First(..)));
        assert!(matches!(
            join("docs", 1, json!({"filter":{"b":2,"a":1}}), "default"),
            Reader::Waiting(_)
        ));
        let other = || async { same() };
        let args = json!({"filter":{"a":1,"b":2}});
        for separate in [
            join("docs@tenant", 1, args.clone(), "default"),
            join("docs", 2, args.clone(), "default"),
            join("docs", 1, json!({}), "default"),
            join("docs", 1, args, "rule#1"),
            CALL_TENANT.scope(Some("tenant".into()), other()).await,
            REQUEST_PROFILE
                .scope(Some("restricted".into()), other())
                .await,
            REMOTE_CLIENT.scope(Some("remote-id".into()), other()).await,
            crate::child::CALL_ROOT
                .scope(Some("/project".into()), other())
                .await,
            crate::child::CALL_SESSION
                .scope(Some(crate::child::CallSession::default()), other())
                .await,
        ] {
            assert!(matches!(separate, Reader::First(..)));
        }
        drop(first);
        assert!(reads.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_or_dropped_exchanges_release_all_waiters_and_are_not_reused() {
        let reads = Arc::new(SharedReads::default());
        let join = || reads.join(Some(ReadKey::new("docs", "get_page", &json!({}), 1, 0)));
        let first = join();
        let waiting = join();
        let failed: Outcome = Err("offline".into());
        assert_eq!(first.run(async { failed.clone() }).await, failed);
        assert_eq!(
            waiting.run(async { panic!("unexpected retry") }).await,
            failed
        );
        let interrupted = join();
        let waiting = join();
        drop(interrupted);
        let error = waiting
            .run(async { panic!("unexpected retry") })
            .await
            .unwrap_err();
        assert!(crate::child::is_unknown_outcome(&error));
        assert!(matches!(join(), Reader::First(..)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn five_readers_keep_individual_checks_and_audits_across_disconnect_and_write() {
        use crate::config::{ProxyConfig, ServerConfig};
        use crate::proxy::{indexed_tools_from_servers, ProxyServer};
        use std::time::Duration;
        use tokio::time::timeout;

        // Hold the first reply until the next physical read. No timing assumptions:
        // the write must allow a new read while the old one is still pending.
        let script = r#"
            reply() {
                printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$1" "$2"
            }
            count=0
            while IFS= read -r line; do
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
                    *'"method":"tools/list"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"get_page","description":"Read","inputSchema":{"type":"object","properties":{"page":{"type":"integer"}}},"annotations":{"readOnlyHint":true}},{"name":"write_page","description":"Write","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":false}}]}}\n' "$id" ;;
                    *'"name":"write_page"'*) reply "$id" written ;;
                    *'"name":"get_page"'*)
                        count=$((count+1))
                        if [ "$count" = 1 ] || [ "$count" = 3 ]; then held=$id; continue; fi
                        reply "$id" "$count"
                        if [ "$count" = 2 ] || [ "$count" = 4 ]; then reply "$held" "$((count-1))"; fi ;;
                esac
            done"#;
        let server = ServerConfig {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: HashMap::new(),
            pool: 1,
            request_timeout_secs: Some(8),
            sandbox: None,
            inherit_env: Vec::new(),
            url: None,
            headers: HashMap::new(),
            oauth: false,
            tenant: None,
            idle_timeout: None,
            launch: Default::default(),
            vault_write: Vec::new(),
            vault_read: Vec::new(),
            serve_skills: false,
            permission_request: None,
        };
        let mut hub = ProxyServer::new(ProxyConfig {
            servers: [("fixture".into(), server)].into(),
            response_cache: crate::response_cache::CacheSettings::from_json(&json!({"tools":[
                {"server":"fixture","tool":"get_page","shareStatelessReads":true}
            ]}))
            .unwrap(),
            ..Default::default()
        });
        let dir = std::env::temp_dir().join(format!("mcphub-reads-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let audit = dir.join("audit.jsonl");
        hub.audit = Arc::new(crate::audit::AuditLogger::new(audit.clone()));
        hub.usage_writer = Arc::new(crate::metrics::UsageWriter::new(
            dir.join("stats"),
            Duration::from_secs(60),
        ));
        hub.tenants = Arc::new(crate::tenant::Registry::new(dir.join("projects.json")));
        let tools = hub.child_manager.start_server("fixture").await.unwrap();
        hub.search_engine
            .lock()
            .await
            .build_index(indexed_tools_from_servers(
                &[("fixture".into(), tools)].into(),
            ));
        let hub = Arc::new(hub);
        let read = |id: usize, bypass: bool| {
            let hub = hub.clone();
            tokio::spawn(async move {
                let page = if id == 2 { json!("1") } else { json!(1) };
                let reply = hub.handle_execute(Some(json!(id)), json!({
                    "server":"fixture","tool":"get_page","arguments":{"page":page},"bypass_cache":bypass
                })).await;
                assert_eq!(reply.id, Some(json!(id)));
                reply
            })
        };
        let wait_for = async |count: usize| {
            timeout(Duration::from_secs(4), async {
                loop {
                    if hub
                        .shared_reads
                        .0
                        .lock()
                        .unwrap()
                        .values()
                        .any(|tx| tx.receiver_count() == count)
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap()
        };
        let first = read(1, false);
        wait_for(0).await;
        let others: Vec<_> = (2..=5).map(|id| read(id, false)).collect();
        wait_for(4).await;
        hub.config.lock().await.permissions.default = crate::permissions::Action::Deny;
        assert!(read(6, false).await.unwrap().error.is_some());
        hub.config.lock().await.permissions.default = crate::permissions::Action::Allow;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let write = hub
            .handle_execute(
                Some(json!(7)),
                json!({"server":"fixture","tool":"write_page"}),
            )
            .await;
        assert_eq!(write.result.unwrap()["content"][0]["text"], "written");
        let fresh = read(8, false).await.unwrap().result.unwrap();
        assert_eq!(fresh["content"][0]["text"], "2");
        for (index, pending) in others.into_iter().enumerate() {
            let reply = pending.await.unwrap().result.unwrap();
            assert_eq!(reply.get("_arguments_coerced").is_some(), index == 0);
            assert_eq!(reply["content"][usize::from(index == 0)]["text"], "1");
        }
        let cached = read(9, false).await.unwrap().result.unwrap();
        assert_eq!(cached["_cache"]["hit"], true);
        assert_eq!(cached["content"][0]["text"], "2");
        hub.response_cache.invalidate_server("fixture");
        let older = read(10, false);
        wait_for(0).await;
        let second = read(11, false);
        wait_for(1).await;
        let bypassed = read(12, true).await.unwrap().result.unwrap();
        assert_eq!(bypassed["content"][0]["text"], "4");
        for pending in [older, second] {
            assert_eq!(
                pending.await.unwrap().result.unwrap()["content"][0]["text"],
                "3"
            );
        }
        let refreshed = read(13, false).await.unwrap().result.unwrap();
        assert_eq!(refreshed["_cache"]["hit"], true);
        assert_eq!(refreshed["content"][0]["text"], "4");
        assert_eq!(hub.metrics.lock().await.tools["fixture__get_page"].calls, 4);
        {
            let metrics = hub.metrics.lock().await;
            let tool = serde_json::to_value(&metrics.tools["fixture__get_page"]).unwrap();
            assert_eq!(tool["coalesced_reads"], 5);
            assert_eq!(tool["samples"], 4);
            assert_eq!(tool["cache_hits"], 2);
            let usage = crate::metrics::cache_usage(&metrics.tools, metrics.servers.keys());
            assert_eq!(usage.total.coalesced_reads, 5);
            assert_eq!(
                usage.servers["fixture"].tools["get_page"].coalesced_reads,
                5
            );
        }
        assert!(hub.shared_reads.0.lock().unwrap().is_empty());
        timeout(Duration::from_secs(3), async {
            while !std::fs::read_to_string(&audit).is_ok_and(|lines| lines.lines().count() == 13) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // A forced idle policy disallows joining live requests, but does
        // not revoke the ordinary cache policy for this read.
        hub.config
            .lock()
            .await
            .servers
            .get_mut("fixture")
            .unwrap()
            .idle_timeout = Some(crate::config::IdleTimeout::Never);
        assert!(!hub.stateless_instance("fixture", "fixture").await);
        hub.response_cache.invalidate_server("fixture");
        let miss = read(14, false).await.unwrap().result.unwrap();
        assert_eq!(miss["content"][0]["text"], "5");
        let hit = read(15, false).await.unwrap().result.unwrap();
        assert_eq!(hit["_cache"]["hit"], true);
        assert_eq!(hit["content"][0]["text"], "5");
        assert_eq!(hub.metrics.lock().await.tools["fixture__get_page"].calls, 5);
        timeout(Duration::from_secs(3), async {
            while !std::fs::read_to_string(&audit).is_ok_and(|lines| lines.lines().count() == 15) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        hub.child_manager.stop_all().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
