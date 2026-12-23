//! Native MCP server exposed over stdio by `McpHub client`.
//!
//! Exposes the 7 base McpHub tools (`mcphub_bootstrap`, `mcphub_search`, `mcphub_call`,
//! `mcphub_batch`, `mcphub_run`, `mcphub_status`, `mcphub_savings`), local virtual tools
//! (`mcphub/read_result`, `mcphub/search_result`, `mcphub/call_result`), and optional
//! SEP-2640 Agent Skills (`skills/list`, `skills/get`, `resources/list`, `resources/read`,
//! `resources/directory/read`, `subscriptions/listen`).

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::Either;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, DiscoverResult, ErrorCode, ErrorData,
    GetSkillRequestParams, GetSkillResult, Implementation, InitializeRequestParams,
    InitializeResult, JsonObject, JsonRpcError, JsonRpcMessage, JsonRpcRequest,
    ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult,
    ReadResourceRequestParams, ReadResourceResponse, ResultType, ServerCapabilities, ServerConfig,
    SubscriptionFilter, Tool, ToolAnnotations,
};
use rmcp::service::{
    Peer, RequestContext, RoleServer, RxJsonRpcMessage, SubscriptionContext, TxJsonRpcMessage,
};
use rmcp::transport::Transport;
use rmcp::ServerHandler;
use serde_json::{json, Map, Value};
use tokio::sync::broadcast;

use crate::native_client::memory::{
    bootstrap_description, memory_failure, read_memory_source, recent_hook_injection,
    HookConversation, MemoryConfigResult, MemorySource,
};
use crate::native_client::pending::PendingCallStore;
use crate::native_client::projects::{inside_workspace, server_key, ProjectConfig, ProjectsState};
use crate::native_client::relaunch::{self, RelaunchState};
use crate::native_client::routing::{
    append_routing_to_call_description, build_routing_table, routing_text_limit_for, RoutingServer,
    ROUTING_TEXT_LIMIT, ROUTING_TOOL_NAME,
};
use crate::native_client::shaping::{
    extract_text, read_stored_result, search_stored_result, shape_batch_result, shape_child_result,
    text_result, with_structured_text, OutputFormat, ResultStore, ShapingOptions,
};
use crate::native_client::skills::{announce_skills_in_tools, skills_notice, AgentSkillsCatalog};
use crate::native_client::suggestions::{
    is_unknown_server_text, split_qualified_tool, with_argument_schema, with_unknown_suggestions,
    SchemaCacheReader,
};
use crate::native_client::tokens::{json_bytes, result_metrics, result_tokens, ResultMetrics};
use crate::native_client::transport::{HubCallError, SharedBridge};
use crate::native_client::usage::{
    approximate_tokens, shaping_savings, HubCatalogSize, UsageTracker,
};

const HUB_LOCAL_SERVER: &str = "mcphub";
const HUB_SERVER_NAME: &str = "McpHub";
const RUN_USAGE_KEY: &str = "mcphub_run";
const SKILLS_FIRST_READ_WAIT: Duration = Duration::from_secs(10);
const CLIENT_INFO_META_KEY: &str = "io.modelcontextprotocol/clientInfo";
const CONVERSATION_META_KEY: &str = "com.soflution.mcphub/conversationId";
const HUB_INSTRUCTIONS: &str = "On mcphub_call and on each call of mcphub_batch, pass fields (keys to keep in each row) and max_rows whenever you expect a list (rows, logs, issues, invoices): the result comes back several times smaller. When a task needs three or more tool calls and you do not have to read a result to decide the next call (loops, filters, lookups feeding each other), send one mcphub_run script instead of separate calls: one round trip, and only its return value comes back. Batch independent reads with distinct ids. For known form steps on one Rocketwright tab, use one fl_act with fill, a safe action and a wait for the expected state. Use its final snapshot. Refresh stale refs with fl_snapshot. Stop before human decisions, external effects or uncertain results. Verify effects by reading, never replay a submission.";
const SECURITY_NOTICE: &str = "McpHub has blocked these tools. Tell the user now, in one or two sentences: which server and tool, and why. Do not approve them yourself; the user decides after review.";

/// Optional host contract on tools/call: only send the current thread's
/// SessionStart id, never a parent agent's id. Require clientInfo on this
/// same request. CLAUDE_CODE_SESSION_ID can outlive /clear in a stdio server.
fn hook_conversation(meta: &rmcp::model::MetaObject) -> Option<HookConversation> {
    let name = meta.get(CLIENT_INFO_META_KEY)?.get("name")?.as_str()?;
    if !crate::native_client::routing::reads_instructions(Some(name)) {
        return None;
    }
    HookConversation::claude(meta.get(CONVERSATION_META_KEY)?.as_str()?)
}

// Self-reported evidence only. No effect on policies, identities or access.
fn receipt(meta: &rmcp::model::MetaObject) -> Option<(&str, &Value)> {
    let client = meta
        .get(CLIENT_INFO_META_KEY)?
        .get("name")?
        .as_str()?
        .trim();
    let id = meta.get(CONVERSATION_META_KEY)?.as_str()?.trim();
    if client.is_empty() || id.is_empty() || id.len() > 256 {
        return None;
    }
    Some((client, meta.get("com.soflution.mcphub/contextReceipt")?))
}
fn acknowledged(notice: &str, digest: Option<&str>) -> bool {
    use sha2::{Digest, Sha256};
    digest.is_some_and(|d| d == format!("{:x}", Sha256::digest(notice.as_bytes())))
}
/// Transport wrapper that gates MCP 2026-07-28 `server/discover` when `serve_skills` is disabled:
/// responds with JSON-RPC `-32601` (Method not found) instead of `rmcp`'s `-32602` /
/// `UNSUPPORTED_PROTOCOL_VERSION`, preserving exact parity with `client/test-skills.js`.
pub struct ProtocolGateTransport<T> {
    inner: T,
    allow_modern: bool,
    pending_errors: std::collections::VecDeque<TxJsonRpcMessage<RoleServer>>,
    /// Calls in progress and the conversation's `initialize`, for a relaunch on a new binary.
    relaunch: Option<Arc<RelaunchState>>,
    /// Messages replayed to rmcp before stdin after a relaunch.
    replay: std::collections::VecDeque<RxJsonRpcMessage<RoleServer>>,
    /// Id of the replayed `initialize`: the agent already has its answer.
    swallow_answer: Option<String>,
}

impl<T> ProtocolGateTransport<T> {
    pub fn new(inner: T, allow_modern: bool) -> Self {
        Self {
            inner,
            allow_modern,
            pending_errors: std::collections::VecDeque::new(),
            relaunch: None,
            replay: std::collections::VecDeque::new(),
            swallow_answer: None,
        }
    }

    /// Tracks the conversation for [`crate::native_client::relaunch`] and replays a handover.
    #[cfg(unix)]
    pub fn with_relaunch(
        mut self,
        state: Arc<RelaunchState>,
        handover: &relaunch::Handover,
    ) -> Self {
        self.replay = handover.replay();
        self.swallow_answer = handover
            .initialize
            .as_ref()
            .and(handover.initialize_id.clone());
        self.relaunch = Some(state);
        self
    }
}

impl<T> Transport<RoleServer> for ProtocolGateTransport<T>
where
    T: Transport<RoleServer> + Send,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let answered = relaunch::answered_id(&item);
        if self.swallow_answer.is_some() && answered == self.swallow_answer {
            self.swallow_answer = None;
            return Either::Left(std::future::ready(Ok(())));
        }
        let send = self.inner.send(item);
        Either::Right(match &self.relaunch {
            Some(state) => Either::Left(state.track_send(answered, send)),
            None => Either::Right(send),
        })
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        if let Some(msg) = self.replay.pop_front() {
            return Some(msg);
        }
        loop {
            while let Some(err_msg) = self.pending_errors.pop_front() {
                let _ = self.inner.send(err_msg).await;
            }
            let msg = self.inner.receive().await?;
            if !self.allow_modern {
                if let JsonRpcMessage::Request(JsonRpcRequest { id, request, .. }) = &msg {
                    if matches!(request, rmcp::model::ClientRequest::DiscoverRequest(_)) {
                        let err = JsonRpcError::new(
                            Some(id.clone()),
                            ErrorData::new(
                                ErrorCode::METHOD_NOT_FOUND,
                                "Method not found: server/discover",
                                None,
                            ),
                        );
                        self.pending_errors.push_back(JsonRpcMessage::Error(err));
                        continue;
                    }
                }
            }
            if let Some(state) = &self.relaunch {
                state.on_receive(&msg);
            }
            return Some(msg);
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// Runtime paths and configuration shared across every handler on `NativeClientServer`.
pub struct ClientContext {
    pub recall: Option<(crate::recall::Recall, Option<[u8; 32]>)>,
    pub shortcuts: Vec<String>,
    pub hub_config_path: PathBuf,
    pub agents_directory: PathBuf,
    pub home_directory: PathBuf,
    pub session_id: String,
    pub routing_entries: Vec<RoutingServer>,
    pub bridge: SharedBridge,
    pub projects: Arc<Mutex<ProjectsState>>,
    pub usage: Arc<Mutex<UsageTracker>>,
    pub schema_cache: Arc<Mutex<SchemaCacheReader>>,
    pub results: Arc<ResultStore>,
    pub pending: Arc<PendingCallStore>,
    pub skills: Option<Arc<AgentSkillsCatalog>>,
    pub base_tools: Vec<Tool>,
    pub hub_catalog: HubCatalogSize,
}

struct ChildCallParams<'a> {
    batch: Option<(u64, usize)>,
    server: &'a str,
    tool: &'a str,
    args: Map<String, Value>,
    bypass_cache: Option<bool>,
    confirmation_token: Option<&'a str>,
    working_dir: Option<&'a str>,
    project_config: Option<&'a ProjectConfig>,
}

/// Full native Rust MCP client server.
#[derive(Clone)]
pub struct NativeClientServer {
    ctx: Arc<ClientContext>,
    caller_name: Arc<Mutex<String>>,
    feedback_thread: Option<u64>,
    initialized: Arc<Mutex<Option<(String, String)>>>,
    legacy_peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    skills_changed_tx: broadcast::Sender<()>,
}

impl NativeClientServer {
    pub fn new(ctx: Arc<ClientContext>) -> Self {
        let (skills_changed_tx, _) = broadcast::channel(16);
        let legacy_peer: Arc<Mutex<Option<Peer<RoleServer>>>> = Arc::new(Mutex::new(None));

        if let Some(ref catalog) = ctx.skills {
            let tx = skills_changed_tx.clone();
            let peer_slot = Arc::clone(&legacy_peer);
            catalog.set_on_changed(Arc::new(move || {
                let _ = tx.send(());
                let maybe_peer = peer_slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(peer) = maybe_peer {
                    tokio::spawn(async move {
                        let _ = peer.notify_resource_list_changed().await;
                    });
                }
            }));
        }

        Self {
            ctx,
            feedback_thread: None,
            initialized: Default::default(),
            caller_name: Arc::new(Mutex::new(String::new())),
            legacy_peer,
            skills_changed_tx,
        }
    }

    fn skills_enabled(&self) -> bool {
        self.ctx.skills.is_some()
    }

    fn process_cwd() -> String {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .to_string_lossy()
            .into_owned()
    }

    fn event(&self, client: &str, event: &str) {
        self.ctx
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .context_event(client, event);
    }
    fn current_caller_name(&self) -> String {
        self.caller_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update_caller_from_meta(&self, meta: &rmcp::model::MetaObject) -> String {
        if let Some(name) = meta
            .get(CLIENT_INFO_META_KEY)
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
        {
            let mut guard = self.caller_name.lock().unwrap_or_else(|e| e.into_inner());
            *guard = name.to_string();
            return name.to_string();
        }
        self.current_caller_name()
    }

    fn set_caller_name(&self, name: &str) {
        let mut guard = self.caller_name.lock().unwrap_or_else(|e| e.into_inner());
        *guard = name.to_string();
    }

    fn is_claude_code_client(&self) -> bool {
        self.current_caller_name()
            .to_ascii_lowercase()
            .starts_with("claude-code")
    }

    fn routing_table_beside(&self, text: &str, client_name: Option<&str>) -> String {
        let overhead = text.len() + "\n\n".len();
        let budget = routing_text_limit_for(client_name).saturating_sub(overhead);
        build_routing_table(&self.ctx.routing_entries, budget)
    }

    fn hub_instructions_with(&self, notice: Option<&str>, client_name: Option<&str>) -> String {
        let advice = match notice {
            Some(n) if !n.is_empty() => format!("{HUB_INSTRUCTIONS} {n}"),
            _ => HUB_INSTRUCTIONS.to_string(),
        };
        let table = self.routing_table_beside(&advice, client_name);
        if table.is_empty() {
            advice
        } else {
            format!("{table}\n\n{advice}")
        }
    }

    fn build_server_config(&self, client_name: Option<&str>) -> ServerConfig {
        let capabilities = if self.skills_enabled() {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_resources_list_changed()
                .enable_skills_with_directory_read()
                .build()
        } else {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build()
        };
        let notice = skills_notice(&self.ctx.agents_directory, client_name);
        let instructions = self.hub_instructions_with(notice.as_deref(), client_name);
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(HUB_SERVER_NAME, "1.4.0"))
            .with_instructions(instructions)
    }

    fn hub_context(&self, working_dir: Option<&str>) -> Map<String, Value> {
        let cwd = Self::process_cwd();
        let caller = self.current_caller_name();
        let agent: String = caller.trim().chars().take(40).collect();
        let mut inner = Map::new();
        if let Some(wd) = working_dir.filter(|s| !s.is_empty()) {
            inner.insert("working_dir".into(), Value::String(normalize_path_str(wd)));
        }
        inner.insert("cwd".into(), Value::String(cwd));
        if let Some(thread) = self.feedback_thread {
            inner.insert("feedback_thread".into(), Value::from(thread));
        }
        inner.insert("session".into(), Value::String(self.ctx.session_id.clone()));
        if !agent.is_empty() {
            inner.insert("client".into(), Value::String(agent));
        }
        let mut out = Map::new();
        out.insert("_mcphub_context".into(), Value::Object(inner));
        out
    }

    async fn assert_tenant_support(&self, working_dir: Option<&str>) -> Result<(), String> {
        let cwd = Self::process_cwd();
        let tenant = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            guard.tenant_of(working_dir, &cwd)?
        };
        if let Some(tenant_name) = tenant {
            let caps = self
                .ctx
                .bridge
                .daemon_capabilities()
                .await
                .map_err(|e| e.to_string())?;
            if !caps.enforces_tenants {
                return Err(format!(
                    "This folder belongs to tenant \"{tenant_name}\" but the running McpHub daemon is too old to isolate tenant accounts. Update McpHub before calling any server from here."
                ));
            }
        }
        Ok(())
    }

    async fn dispatch_tool(
        &self,
        name: &str,
        args: Map<String, Value>,
        conversation: Option<&HookConversation>,
        digest: Option<&str>,
    ) -> Result<CallToolResult, ErrorData> {
        let value = match name {
            "mcphub_bootstrap" => self.handle_bootstrap(args, conversation, digest).await,
            "mcphub_search" => self.handle_search(args).await,
            "mcphub_call" => self.handle_call(args).await,
            PLUGIN_READ => self.handle_call(plugin_read_request(&args)?).await,
            "mcphub_batch" => self.handle_batch(args).await,
            "mcphub_run" => self.handle_run(args).await,
            "mcphub_status" => self.handle_status(args).await,
            "mcphub_savings" => self.handle_savings().await,
            other => {
                return Err(ErrorData::invalid_params(
                    format!("Unknown tool '{other}'"),
                    None,
                ));
            }
        };
        Ok(value_to_call_tool_result(value))
    }

    async fn handle_bootstrap(
        &self,
        args: Map<String, Value>,
        conversation: Option<&HookConversation>,
        digest: Option<&str>,
    ) -> Value {
        let project_arg = args.get("project").and_then(Value::as_str);
        let working_dir = args.get("working_dir").and_then(Value::as_str);
        let hints = args.get("hints").and_then(Value::as_str);
        let cwd = Self::process_cwd();

        let (project_name, project_config) = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            match guard.resolve_project(project_arg, working_dir, &cwd) {
                Ok(Some((name, cfg))) => (Some(name.to_string()), Some(cfg.clone())),
                Ok(None) => (None, None),
                Err(err) => return error_value(&err, "error"),
            }
        };

        let candidate = working_dir.map(normalize_path_str);
        let workspace = candidate
            .as_deref()
            .and_then(|c| {
                project_config.as_ref().and_then(|cfg| {
                    cfg.workspaces
                        .iter()
                        .find(|root| inside_workspace(c, root))
                        .cloned()
                })
            })
            .or_else(|| working_dir.map(ToOwned::to_owned))
            .or_else(|| {
                project_config
                    .as_ref()
                    .and_then(|cfg| cfg.workspaces.first().cloned())
            });

        let Some(workspace) = workspace else {
            let security_alerts = self
                .ctx
                .bridge
                .read_daemon_status()
                .await
                .ok()
                .and_then(|s| s.get("securityAlerts").cloned())
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let mut out = Map::new();
            if !security_alerts.is_empty() {
                out.insert("securityAlerts".into(), Value::Array(security_alerts));
                out.insert(
                    "securityNotice".into(),
                    Value::String(SECURITY_NOTICE.into()),
                );
            }
            out.insert("project".into(), Value::Null);
            out.insert(
                "policy".into(),
                Value::String("none: no working folder given, every server is reachable".into()),
            );
            out.insert(
                "memory".into(),
                Value::String(
                    "No project memory recalled. Pass working_dir to get it, if you work in a folder."
                        .into(),
                ),
            );
            return json_text_result(&Value::Object(out), false);
        };

        {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_bootstrap_conversation();
        }

        let (memory_map, status_res) = tokio::join!(
            self.bootstrap_memory(project_name.as_deref(), &workspace, hints, conversation),
            self.ctx.bridge.read_daemon_status(),
        );
        let security_alerts = status_res
            .ok()
            .and_then(|s| s.get("securityAlerts").cloned())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let caller = self.current_caller_name();
        let skills = skills_notice(&self.ctx.agents_directory, Some(&caller));

        let mut out = Map::new();
        if let Some(s) = skills {
            let repeated = self
                .initialized
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|(who, body)| who == &caller && body.ends_with(&s));
            if repeated || acknowledged(&s, digest) {
                self.event(&caller, "skillSkipped");
            } else {
                out.insert("skills".into(), Value::String(s));
            }
        }
        if !security_alerts.is_empty() {
            out.insert("securityAlerts".into(), Value::Array(security_alerts));
            out.insert(
                "securityNotice".into(),
                Value::String(SECURITY_NOTICE.into()),
            );
        }
        out.insert(
            "project".into(),
            project_name.map(Value::String).unwrap_or(Value::Null),
        );
        // A client can bootstrap a different project than its startup directory.
        // Never attach routes for another directory, tenant or changed policy.
        if !self.ctx.shortcuts.is_empty()
            && !out.contains_key("securityAlerts")
            && working_dir == Some(cwd.as_str())
            && project_config
                .as_ref()
                .is_none_or(|cfg| cfg.tenant.is_none())
            && self.ctx.recall.as_ref().is_some_and(|(saved, policy)| {
                *policy == project_config.as_ref().map(|cfg| cfg.policy_digest)
                    && self
                        .ctx
                        .hub_config_path
                        .parent()
                        .and_then(crate::recall::Recall::local)
                        .is_some_and(|current| current.for_policy(*policy) == *saved)
            })
        {
            out.insert("knownTools".into(), json!(self.ctx.shortcuts));
            out.insert("next".into(), json!("Exact match: use mcphub_call directly with current arguments. Otherwise search. Permissions apply."));
        }
        out.insert("workspace".into(), Value::String(workspace));

        if let Some(cfg) = project_config {
            out.insert("aliases".into(), Value::Object(cfg.aliases));
            if let Some(tenant) = cfg.tenant {
                out.insert("tenant".into(), Value::String(tenant));
                out.insert(
                    "tenantServers".into(),
                    Value::Array(
                        cfg.credential_servers
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    ),
                );
                out.insert(
                    "sharedServers".into(),
                    Value::Array(cfg.shared_servers.into_iter().map(Value::String).collect()),
                );
                out.insert(
                    "tenantNote".into(),
                    Value::String(
                        "Client accounts: from this folder, tenantServers answer with the client tokens, sharedServers and servers marked \"scope\": \"global\" answer as usual, and any other server that needs a token only answers once that token is stored in the client vault. Always pass working_dir.".into(),
                    ),
                );
            } else {
                out.insert(
                    "allowedServers".into(),
                    Value::Array(cfg.allowed_servers.into_iter().map(Value::String).collect()),
                );
            }
            if !cfg.owned_servers.is_empty() {
                out.insert(
                    "ownedServers".into(),
                    Value::Array(cfg.owned_servers.into_iter().map(Value::String).collect()),
                );
            }
        } else {
            out.insert(
                "policy".into(),
                Value::String(
                    "none: no McpHub project mapping for this folder, every server is reachable"
                        .into(),
                ),
            );
        }

        for (k, v) in memory_map {
            out.insert(k, v);
        }
        json_text_result(&Value::Object(out), false)
    }

    async fn bootstrap_memory(
        &self,
        project_name: Option<&str>,
        workspace: &str,
        hints: Option<&str>,
        conversation: Option<&HookConversation>,
    ) -> Map<String, Value> {
        let source = match read_memory_source(&self.ctx.hub_config_path, &self.ctx.home_directory) {
            MemoryConfigResult::Source(s) => s,
            MemoryConfigResult::Disabled => return Map::new(),
            MemoryConfigResult::Error(err) => {
                let mut m = Map::new();
                m.insert("memoryError".into(), Value::String(err));
                return m;
            }
        };

        if let Some(injected_at) = recent_hook_injection(
            source.injection_trace.as_deref(),
            workspace,
            conversation,
            &self.ctx.home_directory,
        ) {
            let mut m = Map::new();
            self.event("claude-code", "memorySkipped");
            let suffix = if source.injected_arguments.is_some() {
                " Only episodes matching the hints follow."
            } else {
                ""
            };
            m.insert(
                "memory".into(),
                Value::String(format!(
                    "Already in context: injected at {injected_at} by the {} SessionStart hook.{suffix} For a targeted lookup, call mcphub_call with server {}, tool {} and hints.",
                    source.server, source.server, source.tool
                )),
            );
            if let Some(ref injected_args) = source.injected_arguments {
                let trimmed_hints = hints.map(str::trim).unwrap_or("");
                if trimmed_hints.is_empty() {
                    m.insert("episodes".into(), Value::Array(Vec::new()));
                } else {
                    match self
                        .memory_call(
                            &source,
                            project_name,
                            workspace,
                            trimmed_hints,
                            Some(injected_args),
                        )
                        .await
                    {
                        Ok(res) => {
                            let txt = extract_text(&res);
                            let eps = serde_json::from_str::<Value>(&txt)
                                .ok()
                                .and_then(|mut v| v.get_mut("episodes").map(Value::take))
                                .unwrap_or_else(|| Value::Array(Vec::new()));
                            m.insert("episodes".into(), eps);
                        }
                        Err(err) => {
                            m.insert("memoryError".into(), Value::String(err));
                        }
                    }
                }
            }
            return m;
        }

        let effective_hints = hints.filter(|h| !h.is_empty()).unwrap_or("project context");
        match self
            .memory_call(
                &source,
                project_name,
                workspace,
                effective_hints,
                Some(&source.arguments),
            )
            .await
        {
            Ok(res) => {
                let txt = extract_text(&res);
                let is_err = res.get("isError").and_then(Value::as_bool) == Some(true);
                if is_err && is_unknown_server_text(&txt) {
                    memory_failure_map(&source, &txt, &self.ctx.hub_config_path)
                } else {
                    let mut m = Map::new();
                    m.insert("memory".into(), Value::String(txt.into_owned()));
                    m
                }
            }
            Err(err) => memory_failure_map(&source, &err, &self.ctx.hub_config_path),
        }
    }

    async fn memory_call(
        &self,
        source: &MemorySource,
        project_name: Option<&str>,
        workspace: &str,
        hints: &str,
        extra_args: Option<&Map<String, Value>>,
    ) -> Result<Value, String> {
        let mut inner_args = Map::new();
        inner_args.insert("working_dir".into(), Value::String(workspace.to_string()));
        if let Some(p) = project_name {
            inner_args.insert("project".into(), Value::String(p.to_string()));
        }
        inner_args.insert("hints".into(), Value::String(hints.to_string()));
        if let Some(extra) = extra_args {
            for (k, v) in extra {
                inner_args.insert(k.clone(), v.clone());
            }
        }

        let mut call_args = self.hub_context(Some(workspace));
        call_args.insert("server".into(), Value::String(source.server.clone()));
        call_args.insert("tool".into(), Value::String(source.tool.clone()));
        call_args.insert("arguments".into(), Value::Object(inner_args));
        call_args.insert("bypass_cache".into(), Value::Bool(true));

        let res = self
            .ctx
            .bridge
            .call_hub_tool("mcphub_call", call_args, true)
            .await
            .map_err(|e| e.to_string())?;
        let val = serde_json::to_value(&res).unwrap_or(Value::Null);
        self.record_child_result_bytes(json_bytes(&val));
        Ok(val)
    }

    async fn handle_search(&self, mut args: Map<String, Value>) -> Value {
        let project_arg = args
            .remove("project")
            .and_then(|v| v.as_str().map(ToOwned::to_owned));
        let working_dir = args
            .remove("working_dir")
            .and_then(|v| v.as_str().map(ToOwned::to_owned));
        let server_filter = args
            .get("server")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let cwd = Self::process_cwd();

        let (project_name, project_config, owner_err, project_err) = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            let resolved =
                match guard.resolve_project(project_arg.as_deref(), working_dir.as_deref(), &cwd) {
                    Ok(res) => res,
                    Err(err) => return text_result(err, true),
                };
            let o_err = server_filter.as_deref().and_then(|srv| {
                if !guard.owner_allows(srv, working_dir.as_deref(), &cwd) {
                    let owner = guard.server_owner(srv).unwrap_or("unknown");
                    Some(format!(
                        "Server \"{srv}\" belongs to project \"{owner}\": it only answers when working_dir is inside that project's workspace."
                    ))
                } else {
                    None
                }
            });
            let p_err = server_filter.as_deref().and_then(|srv| {
                if let Some((pname, cfg)) = resolved {
                    if !guard.project_allows(cfg, srv) {
                        return Some(format!(
                            "Server \"{srv}\" is not allowed for project \"{pname}\"."
                        ));
                    }
                }
                None
            });
            (
                resolved.map(|(n, _)| n.to_string()),
                resolved.map(|(_, c)| c.clone()),
                o_err,
                p_err,
            )
        };

        if let Some(err) = owner_err {
            return text_result(err, true);
        }
        if let Some(err) = project_err {
            return text_result(err, true);
        }

        {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_search_count();
        }

        if let Err(err) = self.assert_tenant_support(working_dir.as_deref()).await {
            return text_result(err, true);
        }

        if let Some(tk) = args.get("top_k").and_then(Value::as_i64) {
            args.insert("top_k".into(), Value::Number(tk.clamp(1, 50).into()));
        }
        for (k, v) in self.hub_context(working_dir.as_deref()) {
            args.insert(k, v);
        }

        if args
            .get("query")
            .and_then(Value::as_str)
            .is_some_and(|q| q.trim_start().starts_with("category:"))
        {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(Value::Object(ctx)) = args.get_mut("_mcphub_context") {
                ctx.insert(
                    "category_scope".into(),
                    guard.category_scope(project_config.as_ref(), working_dir.as_deref(), &cwd),
                );
            }
        }
        let res = match self
            .ctx
            .bridge
            .call_hub_tool("mcphub_search", args, true)
            .await
        {
            Ok(r) => serde_json::to_value(&r).unwrap_or(Value::Null),
            Err(err) => return text_result(err.to_string(), true),
        };
        self.record_child_result_bytes(json_bytes(&res));

        let filtered = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            let proj_ref = project_name.as_deref().zip(project_config.as_ref());
            guard.filter_search_result(res, proj_ref, working_dir.as_deref(), &cwd)
        };
        let tokens = result_tokens(Some(&filtered));
        {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_search_usage(tokens);
        }
        filtered
    }

    /// Answers client-local result tools. Their handles live in this process and must never be
    /// forwarded to the daemon. Returns `None` for any other tool.
    async fn call_local_hub_tool(
        &self,
        tool: &str,
        inner_args: &Map<String, Value>,
        working_dir: Option<&str>,
        cwd: &str,
    ) -> Option<Value> {
        let owner_allows = |srv: &str| {
            self.ctx
                .projects
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .owner_allows(srv, working_dir, cwd)
        };
        match tool {
            "focus_result" | "diff_result" => {
                Some(self.ctx.results.view(tool, inner_args, owner_allows).await)
            }
            "read_result" | "search_result" if inner_args.contains_key("process") => {
                Some(self.ctx.results.process(inner_args, owner_allows).await)
            }
            "read_result" => {
                let handle = inner_args.get("handle").and_then(Value::as_str);
                let offset = inner_args.get("offset").and_then(Value::as_i64);
                let length = inner_args.get("length").and_then(Value::as_i64);
                Some(read_stored_result(
                    &self.ctx.results,
                    handle,
                    offset,
                    length,
                    owner_allows,
                ))
            }
            "search_result" => {
                let handle = inner_args.get("handle").and_then(Value::as_str);
                let query = inner_args.get("query").and_then(Value::as_str);
                let context = inner_args.get("context").and_then(Value::as_i64);
                let max_matches = inner_args.get("max_matches").and_then(Value::as_i64);
                Some(search_stored_result(
                    &self.ctx.results,
                    handle,
                    query,
                    context,
                    max_matches,
                    owner_allows,
                ))
            }
            "call_result" => {
                let handle = inner_args.get("handle").and_then(Value::as_str);
                Some(self.ctx.pending.read_pending(handle).await)
            }
            _ => None,
        }
    }

    async fn handle_call(&self, args: Map<String, Value>) -> Value {
        let named_server = args.get("server").and_then(Value::as_str);
        let named_tool = args.get("tool").and_then(Value::as_str).unwrap_or("");
        let inner_args = args
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let bypass_cache = args.get("bypass_cache").and_then(Value::as_bool);
        let confirmation_token = args.get("confirmation_token").and_then(Value::as_str);
        let project_arg = args.get("project").and_then(Value::as_str);
        let working_dir = args.get("working_dir").and_then(Value::as_str);
        let shaping = pick_shaping(&args);
        let cwd = Self::process_cwd();

        let (child_server, tool) = match split_qualified_tool(named_server, named_tool) {
            Ok(pair) => pair,
            Err(err) => return error_value(&err, "error"),
        };

        // Ordinary child calls should never construct a local processing future.
        if child_server == HUB_LOCAL_SERVER {
            if let Some(local) =
                Box::pin(self.call_local_hub_tool(&tool, &inner_args, working_dir, &cwd)).await
            {
                return local;
            }
        }

        let mut inner_args = inner_args;
        let (project_config, missing_pins) = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            let resolved = match guard.resolve_project(project_arg, working_dir, &cwd) {
                Ok(res) => res,
                Err(err) => return error_value(&err, "error"),
            };
            let args_val = Value::Object(inner_args.clone());
            if let Err(err) = guard.enforce_project_policy(
                resolved,
                &child_server,
                &tool,
                &args_val,
                working_dir,
                &cwd,
            ) {
                return error_value(&err, "error");
            }
            let missing = guard.missing_pinned_args(resolved, &child_server, &tool, &inner_args);
            (resolved.map(|(_, cfg)| cfg.clone()), missing)
        };
        if !missing_pins.is_empty() {
            let schema = {
                let mut cache = self
                    .ctx
                    .schema_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.cached_input_schema(&child_server, &tool)
            };
            if let Some(schema) = schema {
                super::projects::inject_missing_pinned_args(
                    &mut inner_args,
                    &missing_pins,
                    &schema,
                );
            }
        }

        {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_call_count(1);
        }

        let (raw_result, raw_metrics) = match self
            .call_child_with_suggestions(ChildCallParams {
                batch: None,
                server: &child_server,
                tool: &tool,
                args: inner_args,
                bypass_cache,
                confirmation_token,
                working_dir,
                project_config: project_config.as_ref(),
            })
            .await
        {
            Ok(res) => res,
            Err((msg, status)) => return error_value(&msg, &status),
        };

        let unchanged = shaping.raw || raw_result.get("isError") == Some(&Value::Bool(true));
        let shaped = shape_child_result(raw_result, &shaping, &child_server, &self.ctx.results);
        if let Some(raw) = raw_metrics {
            let delivered = if unchanged {
                raw
            } else {
                result_metrics(&shaped)
            };
            self.record_server_usage(&child_server, raw, delivered);
        }
        shaped
    }

    async fn handle_batch(&self, mut args: Map<String, Value>) -> Value {
        let project_arg = args
            .get("project")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let working_dir = args
            .get("working_dir")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let calls = match args.remove("calls") {
            Some(Value::Array(c)) if !c.is_empty() && c.len() <= 20 => c,
            _ => {
                return error_value(
                    "Invalid calls: expected an array of 1 to 20 tool calls.",
                    "error",
                );
            }
        };
        let cwd = Self::process_cwd();

        let (project_name, project_config) = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            match guard.resolve_project(project_arg.as_deref(), working_dir.as_deref(), &cwd) {
                Ok(Some((name, cfg))) => (Some(name.to_string()), Some(cfg.clone())),
                Ok(None) => (None, None),
                Err(err) => return error_value(&err, "error"),
            }
        };

        {
            if let Some(reason) = super::suggestions::unsafe_batch(&calls) {
                return error_value(reason, "error");
            }
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_batch(calls.len() as u64);
        }

        let started_at = Instant::now();
        let batch_timeout = self.ctx.pending.batch_call_before();

        let mut futs = Vec::with_capacity(calls.len());
        let batch = getrandom::u64().ok();
        for (index, call_val) in calls.into_iter().enumerate() {
            let server_clone = self.clone();
            let pname = project_name.clone();
            let pcfg = project_config.clone();
            let wdir = working_dir.clone();
            let cwd_clone = cwd.clone();

            futs.push(async move {
                let id = call_val
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let child_server = call_val
                    .get("server")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let child_tool = call_val
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let child_args = call_val
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let bypass_cache = call_val.get("bypass_cache").and_then(Value::as_bool);
                let shaping = call_val.as_object().map(pick_shaping).unwrap_or_default();

                let label = format!("{child_server}/{child_tool} (batch call \"{id}\")");
                let id_for_task = id.clone();
                let server_for_task = server_clone.clone();

                let work = async move {
                    let (child_server, child_tool) =
                        match split_qualified_tool(Some(child_server.as_str()), &child_tool) {
                            Ok(pair) => pair,
                            Err(err) => {
                                return json!({
                                    "id": id_for_task,
                                    "ok": false,
                                    "status": "error",
                                    "error": err
                                });
                            }
                        };
                    if child_server == HUB_LOCAL_SERVER {
                        if let Some(local) = Box::pin(server_for_task.call_local_hub_tool(
                            &child_tool,
                            &child_args,
                            wdir.as_deref(),
                            &cwd_clone,
                        ))
                        .await
                        {
                            return local_batch_entry(id_for_task, &local);
                        }
                    }
                    let mut child_args = child_args;
                    let policy_check = {
                        let guard = server_for_task
                            .ctx
                            .projects
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let proj_ref = pname.as_deref().zip(pcfg.as_ref());
                        let args_val = Value::Object(child_args.clone());
                        guard
                            .enforce_project_policy(
                                proj_ref,
                                &child_server,
                                &child_tool,
                                &args_val,
                                wdir.as_deref(),
                                &cwd_clone,
                            )
                            .map(|()| {
                                guard.missing_pinned_args(
                                    proj_ref,
                                    &child_server,
                                    &child_tool,
                                    &child_args,
                                )
                            })
                    };
                    let missing_pins = match policy_check {
                        Ok(m) => m,
                        Err(err) => {
                            return json!({
                                "id": id_for_task,
                                "ok": false,
                                "status": "error",
                                "error": err
                            });
                        }
                    };
                    if !missing_pins.is_empty() {
                        let schema = {
                            let mut cache = server_for_task
                                .ctx
                                .schema_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            cache.cached_input_schema(&child_server, &child_tool)
                        };
                        if let Some(schema) = schema {
                            super::projects::inject_missing_pinned_args(
                                &mut child_args,
                                &missing_pins,
                                &schema,
                            );
                        }
                    }

                    let (raw_result, raw_metrics) = match server_for_task
                        .call_child_with_suggestions(ChildCallParams {
                            batch: batch.map(|id| (id, index)),
                            server: &child_server,
                            tool: &child_tool,
                            args: child_args,
                            bypass_cache,
                            confirmation_token: None,
                            working_dir: wdir.as_deref(),
                            project_config: pcfg.as_ref(),
                        })
                        .await
                    {
                        Ok(r) => r,
                        Err((msg, status)) => {
                            return json!({
                                "id": id_for_task,
                                "ok": false,
                                "status": status,
                                "error": msg
                            });
                        }
                    };

                    let status = call_status(&raw_result);
                    let mut entry = Map::new();
                    if status == "confirmation_required" {
                        if let Some(tok) = raw_result
                            .get("_meta")
                            .and_then(|m| m.get("mcphub"))
                            .and_then(|m| m.get("confirmation_token"))
                            .or_else(|| {
                                raw_result
                                    .get("_mcphub")
                                    .and_then(|m| m.get("confirmation_token"))
                            })
                        {
                            entry.insert("confirmation_token".into(), tok.clone());
                        }
                    }
                    let shaped = shape_batch_result(
                        with_structured_text(raw_result),
                        &shaping,
                        &child_server,
                        &server_for_task.ctx.results,
                    );
                    if let Some(raw) = raw_metrics {
                        server_for_task.record_server_usage(
                            &child_server,
                            raw,
                            result_metrics(&shaped.batch_value),
                        );
                    }
                    entry.insert("id".into(), Value::String(id_for_task));
                    entry.insert("ok".into(), Value::Bool(status == "ok"));
                    entry.insert("status".into(), Value::String(status));
                    entry.insert("result".into(), shaped.batch_value);
                    if !shaped.notes.is_empty() {
                        entry.insert(
                            "notes".into(),
                            Value::Array(shaped.notes.into_iter().map(Value::String).collect()),
                        );
                    }
                    Value::Object(entry)
                };

                let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
                tokio::spawn(async move {
                    let result = work.await;
                    let _ = tx.send(result);
                });

                let mut rx = rx;
                match tokio::time::timeout(batch_timeout, &mut rx).await {
                    Ok(Ok(val)) => val,
                    Ok(Err(_)) => json!({
                        "id": id,
                        "ok": false,
                        "status": "error",
                        "error": "batch call cancelled"
                    }),
                    Err(_) => {
                        let (handle, msg) = server_clone
                            .ctx
                            .pending
                            .keep_slow_call(
                                label,
                                async move {
                                    match rx.await {
                                        Ok(late) => {
                                            let is_err = late.get("ok").and_then(Value::as_bool)
                                                != Some(true);
                                            json_text_result(&late, is_err)
                                        }
                                        Err(_) => text_result("batch call cancelled", true),
                                    }
                                },
                                started_at,
                            )
                            .await;
                        json!({
                            "id": id,
                            "ok": false,
                            "status": "pending",
                            "handle": handle,
                            "message": msg
                        })
                    }
                }
            });
        }

        let results = futures_util::future::join_all(futs).await;
        let mut response = Map::new();
        response.insert(
            "project".into(),
            project_name.map_or(Value::Null, Value::String),
        );
        response.insert("results".into(), Value::Array(results));
        json_text_result(&Value::Object(response), false)
    }

    async fn handle_run(&self, args: Map<String, Value>) -> Value {
        let code = args
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let timeout_secs = args.get("timeout_secs").and_then(Value::as_u64);
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let project_arg = args.get("project").and_then(Value::as_str);
        let working_dir = args.get("working_dir").and_then(Value::as_str);
        let cwd = Self::process_cwd();

        let (project_name, project_config) = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            match guard.resolve_project(project_arg, working_dir, &cwd) {
                Ok(Some((name, cfg))) => (Some(name.to_string()), Some(cfg.clone())),
                Ok(None) => (None, None),
                Err(err) => return error_value(&err, "error"),
            }
        };

        let caps = match self.ctx.bridge.daemon_capabilities().await {
            Ok(c) => c,
            Err(err) => return error_value(&err.to_string(), &err.status()),
        };

        let policy = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            let proj_ref = project_name.as_deref().zip(project_config.as_ref());
            guard.run_policy_for(proj_ref, working_dir, &cwd, caps.refuses_run_arguments)
        };

        if policy.is_some() && !caps.enforces_run_policy {
            return text_result(
                "mcphub_run is unavailable here: this folder has project rules and the running McpHub daemon is too old to enforce them inside a script. Update McpHub, or use mcphub_call and mcphub_batch.",
                true,
            );
        }

        {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_run();
        }

        if let Err(err) = self.assert_tenant_support(working_dir).await {
            return error_value(&err, "error");
        }

        let mut call_args = self.hub_context(working_dir);
        call_args.insert("code".into(), Value::String(code));
        if let Some(ts) = timeout_secs {
            call_args.insert("timeout_secs".into(), Value::Number(ts.into()));
        }
        if let Some(ref pol) = policy {
            call_args.insert("policy".into(), pol.clone());
        }

        let raw_result = match self
            .ctx
            .bridge
            .call_hub_tool("mcphub_run", call_args, false)
            .await
        {
            Ok(r) => serde_json::to_value(&r).unwrap_or(Value::Null),
            Err(err) => return error_value(&err.to_string(), &err.status()),
        };
        let raw_metrics = result_metrics(&raw_result);
        self.record_child_result_bytes(raw_metrics.bytes);

        let run_text = extract_text(&raw_result);
        let run_payload = serde_json::from_str::<Value>(&run_text)
            .ok()
            .filter(|v| v.is_object() || v.is_array());
        let is_err = raw_result.get("isError").and_then(Value::as_bool) == Some(true);

        let policy_confirmed = run_payload
            .as_ref()
            .and_then(|p| p.get("policy"))
            .and_then(Value::as_str)
            == Some("enforced")
            || contains_policy_enforced(&run_text);

        let script_calls = run_payload
            .as_ref()
            .and_then(|p| p.get("calls"))
            .and_then(Value::as_u64)
            .or_else(|| extract_script_calls_from_text(&run_text))
            .unwrap_or(0);
        drop(run_payload);
        drop(run_text);

        if !is_err && script_calls > 0 {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_run_calls(script_calls);
        }

        if policy.is_some() && !is_err && !policy_confirmed {
            return text_result(
                "mcphub_run ran but the daemon did not confirm that the project rules were enforced: result withheld. Update McpHub.",
                true,
            );
        }

        let opts = ShapingOptions {
            max_chars: max_chars.map(|n| n as i64),
            ..Default::default()
        };
        let shaped = shape_child_result(raw_result, &opts, HUB_LOCAL_SERVER, &self.ctx.results);
        let run_tokens = if is_err {
            raw_metrics.tokens
        } else {
            result_tokens(Some(&shaped))
        };
        let raw_tokens = raw_metrics.tokens.max(run_tokens);
        {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_day_usage(RUN_USAGE_KEY, run_tokens, raw_tokens);
        }
        shaped
    }

    async fn handle_status(&self, args: Map<String, Value>) -> Value {
        let server_filter = args.get("server").and_then(Value::as_str);
        let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        let working_dir = args.get("working_dir").and_then(Value::as_str);
        let cwd = Self::process_cwd();

        let mut status = match self.ctx.bridge.read_daemon_status().await {
            Ok(Value::Object(map)) => map,
            Ok(_) => return text_result("Invalid daemon status response.", true),
            Err(err) => return text_result(err, true),
        };
        let settings = status.remove("settings");

        let (visible_servers, project_name) = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            let servers = status
                .get("servers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let visible: Vec<Value> = servers
                .into_iter()
                .filter(|child| {
                    let cname = child.get("name").and_then(Value::as_str).unwrap_or("");
                    (server_filter.is_none() || server_filter == Some(cname))
                        && guard.owner_allows(cname, working_dir, &cwd)
                })
                .collect();
            let pname = working_dir
                .and_then(|wd| guard.resolve_project(None, Some(wd), &cwd).ok())
                .flatten()
                .map(|(name, _)| name.to_string());
            (visible, pname)
        };

        if let Some(unused) = status
            .remove("unusedTenantSecrets")
            .and_then(|v| v.as_array().cloned())
        {
            let kept: Vec<Value> = unused
                .into_iter()
                .filter(|entry| {
                    project_name.as_deref().is_some()
                        && entry.get("project").and_then(Value::as_str) == project_name.as_deref()
                })
                .collect();
            if !kept.is_empty() {
                status.insert("unusedTenantSecrets".into(), Value::Array(kept));
            }
        }

        let visible_total = visible_servers.len();
        let shown: Vec<Value> = visible_servers
            .into_iter()
            .filter(|child| {
                all || server_filter.is_some()
                    || child.get("disabled").and_then(Value::as_bool) != Some(true)
            })
            .collect();
        let hidden = visible_total - shown.len();
        status.insert("servers".into(), Value::Array(shown));

        if all {
            if let Some(s) = settings {
                status.insert("settings".into(), s);
            }
            json_text_result(&Value::Object(status), false)
        } else {
            let hidden_part = if hidden > 0 {
                format!(
                    "{hidden} disabled server{} and ",
                    if hidden == 1 { "" } else { "s" }
                )
            } else {
                String::new()
            };
            status.insert(
                "omitted".into(),
                Value::String(format!(
                    "{hidden_part}the hub settings; pass all: true to include them."
                )),
            );
            json_text_result(&Value::Object(status), false)
        }
    }

    async fn handle_savings(&self) -> Value {
        let catalog = {
            let mut reader = self
                .ctx
                .schema_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match reader.catalog_metrics() {
                Ok(metrics) => metrics,
                Err(err) => return text_result(err.to_string(), true),
            }
        };
        let (shared_usage, started_at) = {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.read_shared_totals()
        };

        let hub_cat = self.ctx.hub_catalog;
        let catalog_saved = catalog
            .cursor_catalog_bytes
            .saturating_sub(hub_cat.full_bytes);
        let claude_code_hub_bytes = hub_cat.name_bytes + hub_cat.routing_bytes;
        let claude_code_saved = catalog
            .claude_code_name_bytes
            .saturating_sub(claude_code_hub_bytes);
        let legacy_saved = catalog.full_schema_bytes.saturating_sub(hub_cat.full_bytes);

        let transport = self.ctx.bridge.transport_label().await;
        let process_note = if transport == "daemon" {
            "Child servers are shared with every Cursor window through the McpHub daemon."
        } else {
            "Child servers are spawned per Cursor window. Start the daemon (McpHub install) to share them."
        };

        let mut per_server_rows: Vec<(u64, Value)> = Vec::new();
        let mut total_raw_bytes = 0u64;
        let mut total_measured_bytes = 0u64;
        for (srv, entry) in &shared_usage.by_server {
            total_raw_bytes += entry.raw_bytes;
            total_measured_bytes += entry.measured_bytes;
            let approx = approximate_tokens(entry.result_bytes, entry.tokens, entry.token_bytes);
            let mut row = Map::new();
            row.insert("server".into(), Value::String(srv.clone()));
            row.insert("calls".into(), Value::Number(entry.calls.into()));
            row.insert(
                "resultBytes".into(),
                Value::Number(entry.result_bytes.into()),
            );
            row.insert("approximateTokens".into(), Value::Number(approx.into()));
            for (k, v) in shaping_savings(entry.raw_bytes, entry.measured_bytes) {
                row.insert(k, v);
            }
            per_server_rows.push((approx, Value::Object(row)));
        }
        per_server_rows.sort_by_key(|a| std::cmp::Reverse(a.0));
        let per_server_list: Vec<Value> = per_server_rows.into_iter().map(|(_, v)| v).collect();

        let saved_percent =
            ((catalog_saved as f64 / catalog.cursor_catalog_bytes.max(1) as f64) * 100.0 * 10.0)
                .round()
                / 10.0;

        let caller = self.current_caller_name();
        let client_label = if caller.is_empty() {
            "unknown".to_string()
        } else {
            caller
        };

        let mut out = Map::new();
        out.insert("client".into(), Value::String(client_label));
        if self.is_claude_code_client() {
            out.insert(
                "versusClaudeCodeDeferredLoading".into(),
                json!({
                    "directCatalogBytes": catalog.claude_code_name_bytes,
                    "hubCatalogBytes": claude_code_hub_bytes,
                    "savedBytes": claude_code_saved,
                    "approximateTokensSavedPerConversation": (claude_code_saved as f64 / 4.0).round() as u64,
                    "methodology": "Names against names: Claude Code lists deferred tools as mcp__<server>__<tool> and loads schemas on demand, for the direct catalog as for the 7 McpHub tools. The McpHub side also counts its routing table (the connected servers and what each is for), in context in every conversation. Not counted: usage costs on either side (schemas loaded on demand, mcphub_search results, extra round trips). Bytes divided by four; excludes prompts and tool results."
                }),
            );
        }
        out.insert(
            "catalog".into(),
            json!({
                "servers": catalog.server_count,
                "tools": catalog.tool_count,
                "hubExposedBytes": hub_cat.full_bytes
            }),
        );
        out.insert(
            "versusCursorDeferredLoading".into(),
            json!({
                "directCatalogBytes": catalog.cursor_catalog_bytes,
                "savedBytes": catalog_saved,
                "savedPercent": saved_percent,
                "approximateTokensSavedPerConversation": (catalog_saved as f64 / 4.0).round() as u64,
                "methodology": "Cursor loads tool names plus descriptions truncated to 200 chars and fetches schemas on demand. Bytes divided by four; excludes prompts and tool results."
            }),
        );
        out.insert(
            "versusLegacyEagerLoading".into(),
            json!({
                "directSchemaBytes": catalog.full_schema_bytes,
                "savedBytes": legacy_saved,
                "approximateTokensSaved": (legacy_saved as f64 / 4.0).round() as u64,
                "methodology": "Only relevant for clients that still inject every inputSchema up front. Cursor is not one of them since January 2026."
            }),
        );
        out.insert(
            "process".into(),
            json!({
                "transport": transport,
                "note": process_note
            }),
        );
        out.insert(
            "codeMode".into(),
            json!({
                "runs": shared_usage.runs,
                "callsInsideScripts": shared_usage.run_calls,
                "roundTripsSaved": shared_usage.run_calls.saturating_sub(shared_usage.runs),
                "note": "Each mcphub_run is one round trip, whatever the number of tool calls its script makes."
            }),
        );
        out.insert(
            "perServer".into(),
            json!({
                "servers": per_server_list,
                "shaping": Value::Object(shaping_savings(total_raw_bytes, total_measured_bytes)),
                "note": "Result bytes delivered to the agent by mcphub_call and mcphub_batch, after shaping, counted since this field was added. rawBytes is what the child server returned before shaping, counted since it was added (calls recorded earlier have no raw size and are left out of the savings). Calls made inside mcphub_run scripts are not attributed to a server. approximateTokens counts text at four bytes a token and each image by its pixels, as Claude bills it (ceil(width/28) x ceil(height/28), after downscaling to 2576 px and 4784 tokens); calls recorded before images were counted that way stay at bytes divided by four."
            }),
        );
        out.insert(
            "actualUsage".into(),
            json!({
                "startedAt": started_at,
                "calls": shared_usage.calls,
                "searches": shared_usage.searches,
                "batches": shared_usage.batches,
                "bootstrapCalls": shared_usage.bootstrap_calls,
                "suggestionsServed": shared_usage.suggestions_served,
                "runs": shared_usage.runs,
                "runCalls": shared_usage.run_calls,
                "childResultBytes": shared_usage.child_result_bytes
            }),
        );

        json_text_result(&Value::Object(out), false)
    }

    async fn call_child_with_suggestions(
        &self,
        params: ChildCallParams<'_>,
    ) -> Result<(Value, Option<ResultMetrics>), (String, String)> {
        let ChildCallParams {
            batch,
            server,
            tool,
            args,
            bypass_cache,
            confirmation_token,
            working_dir,
            project_config,
        } = params;

        if let Err(err) = self.assert_tenant_support(working_dir).await {
            return Err((err, "error".to_string()));
        }
        let mut call_args = self.hub_context(working_dir);
        if let (Some((batch, index)), Some(context)) = (batch, call_args.get_mut("_mcphub_context"))
        {
            context["batch"] = json!(batch);
            context["step"] = json!(index);
        }
        let pinned = {
            let guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
            guard.pinned_argument_keys(project_config, server)
        };
        if !pinned.is_empty() {
            if let Some(Value::Object(ctx_obj)) = call_args.get_mut("_mcphub_context") {
                ctx_obj.insert(
                    "pinned_arguments".into(),
                    Value::Array(pinned.into_iter().map(Value::String).collect()),
                );
            }
        }
        call_args.insert("server".into(), Value::String(server.to_string()));
        call_args.insert("tool".into(), Value::String(tool.to_string()));
        call_args.insert("arguments".into(), Value::Object(args));
        if let Some(bc) = bypass_cache {
            call_args.insert("bypass_cache".into(), Value::Bool(bc));
        }
        if let Some(tok) = confirmation_token {
            call_args.insert("confirmation_token".into(), Value::String(tok.to_string()));
        }

        let mut refused_schema: Option<crate::native_client::ordered_json::OrderedValue> = None;
        let mut refused_signature: Option<String> = None;
        let result = match self
            .ctx
            .bridge
            .call_hub_tool("mcphub_call", call_args, false)
            .await
        {
            Ok(res) => {
                let val = serde_json::to_value(res).unwrap_or(Value::Null);
                if val.get("isError").and_then(Value::as_bool) != Some(true) {
                    if let Some((memory, policy)) = &self.ctx.recall {
                        if server != HUB_LOCAL_SERVER
                            && *policy == project_config.map(|cfg| cfg.policy_digest)
                            && working_dir.is_none_or(|dir| dir == Self::process_cwd())
                            && completed(&val)
                        {
                            memory.remember(server, tool);
                        }
                    }
                    if server == "mcphub" && tool == "skill_read" {
                        self.event(&self.current_caller_name(), "skillRead");
                    }
                    let metrics = result_metrics(&val);
                    self.record_child_result_bytes(metrics.bytes);
                    return Ok((val, Some(metrics)));
                }
                // Child bytes refer to the wire response, server usage to the enriched error.
                self.record_child_result_bytes(json_bytes(&val));
                val
            }
            Err(HubCallError::Protocol(err)) => {
                if let Some(ref data) = err.data {
                    refused_schema = data
                        .get("__orderedInputSchema")
                        .and_then(Value::as_str)
                        .and_then(|raw| {
                            crate::native_client::ordered_json::OrderedValue::parse(raw).ok()
                        })
                        .or_else(|| {
                            data.get("inputSchema")
                                .map(crate::native_client::ordered_json::OrderedValue::from_value)
                        });
                    refused_signature = data
                        .get("signature")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                let status = err
                    .data
                    .as_ref()
                    .and_then(|d| d.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_string();
                error_value(
                    &format!("MCP error {}: {}", err.code.0, err.message),
                    &status,
                )
            }
            Err(other) => return Err((other.to_string(), other.status())),
        };

        let cwd = Self::process_cwd();
        let projects_guard = self.ctx.projects.lock().unwrap_or_else(|e| e.into_inner());
        let mut schema_reader = self
            .ctx
            .schema_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (with_sugg, served_suggestion) = with_unknown_suggestions(
            result,
            server,
            tool,
            |srv| projects_guard.is_server_visible(project_config, srv, working_dir, &cwd),
            &mut schema_reader,
        );
        drop(projects_guard);
        let with_schema = with_argument_schema(
            with_sugg,
            server,
            tool,
            refused_schema.as_ref(),
            refused_signature.as_deref(),
            &mut schema_reader,
        );
        drop(schema_reader);
        if served_suggestion {
            let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
            u.record_suggestion_served();
        }
        let metrics = (!is_unknown_server_text(&extract_text(&with_schema)))
            .then(|| result_metrics(&with_schema));
        Ok((with_schema, metrics))
    }

    fn record_child_result_bytes(&self, bytes: u64) {
        let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
        u.record_child_result_bytes(bytes);
    }

    fn record_server_usage(
        &self,
        server: &str,
        raw_result: ResultMetrics,
        delivered: ResultMetrics,
    ) {
        let mut u = self.ctx.usage.lock().unwrap_or_else(|e| e.into_inner());
        u.record_server_usage(server, raw_result, delivered);
    }
}

impl ServerHandler for NativeClientServer {
    fn get_info(&self) -> ServerConfig {
        let caller = self.current_caller_name();
        let name_opt = if caller.is_empty() {
            None
        } else {
            Some(caller.as_str())
        };
        self.build_server_config(name_opt)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }

    fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<InitializeResult, ErrorData>> + Send + '_ {
        let client_name = request.client_info.name.clone();
        self.set_caller_name(&client_name);
        {
            let mut slot = self.legacy_peer.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(context.peer.clone());
        }
        let config = self.build_server_config(Some(&client_name));
        let mut init = InitializeResult::new(config.capabilities)
            .with_protocol_version(config.protocol_version)
            .with_server_info(config.server_info);
        if let Some(instructions) = config.instructions {
            self.event(&client_name, "instructions");
            *self.initialized.lock().unwrap_or_else(|e| e.into_inner()) =
                crate::native_client::routing::reads_instructions(Some(&client_name))
                    .then(|| (client_name, instructions.clone()));
            init = init.with_instructions(instructions);
        }
        std::future::ready(Ok(init))
    }

    fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<DiscoverResult, ErrorData>> + Send + '_ {
        let client_name = self.update_caller_from_meta(&context.meta);
        let name_opt = if client_name.is_empty() {
            None
        } else {
            Some(client_name.as_str())
        };
        let info = self.build_server_config(name_opt);
        std::future::ready(Ok(DiscoverResult::from_server_info(
            vec![ProtocolVersion::V_2026_07_28],
            info,
        )))
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        if !self.skills_enabled() {
            return None;
        }
        let mut filter = SubscriptionFilter::default();
        if requested.resources_list_changed == Some(true) {
            filter.resources_list_changed = Some(true);
        }
        Some(filter)
    }

    fn listen(
        &self,
        context: SubscriptionContext,
    ) -> impl Future<Output = Result<(), ErrorData>> + Send + '_ {
        let mut rx = self.skills_changed_tx.subscribe();
        async move {
            loop {
                tokio::select! {
                    _ = context.cancelled() => return Ok(()),
                    res = rx.recv() => {
                        match res {
                            Ok(()) => {
                                let _ = context.sink().notify_resource_list_changed().await;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let _ = context.sink().notify_resource_list_changed().await;
                            }
                            Err(broadcast::error::RecvError::Closed) => return Ok(()),
                        }
                    }
                }
            }
        }
    }

    fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListSkillsResult, ErrorData>> + Send + '_ {
        self.update_caller_from_meta(&context.meta);
        let skills = self.ctx.skills.clone();
        async move {
            let Some(catalog) = skills else {
                return Err(ErrorData::method_not_found::<
                    rmcp::model::ListSkillsRequestMethod,
                >());
            };
            catalog.wait_first_read(SKILLS_FIRST_READ_WAIT).await;
            Ok(catalog.list_skills())
        }
    }

    fn get_skill(
        &self,
        request: GetSkillRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetSkillResult, ErrorData>> + Send + '_ {
        self.update_caller_from_meta(&context.meta);
        let skills = self.ctx.skills.clone();
        async move {
            let Some(catalog) = skills else {
                return Err(ErrorData::method_not_found::<
                    rmcp::model::GetSkillRequestMethod,
                >());
            };
            catalog.wait_first_read(SKILLS_FIRST_READ_WAIT).await;
            let result = catalog.get_skill(&request.uri);
            if result.is_ok() {
                self.event(&self.current_caller_name(), "skillRead");
            }
            result
        }
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, ErrorData>> + Send + '_ {
        self.update_caller_from_meta(&context.meta);
        let skills = self.ctx.skills.clone();
        async move {
            let Some(catalog) = skills else {
                return Err(ErrorData::method_not_found::<
                    rmcp::model::ListResourcesRequestMethod,
                >());
            };
            catalog.wait_first_read(SKILLS_FIRST_READ_WAIT).await;
            Ok(catalog.list_resources())
        }
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceResponse, ErrorData>> + Send + '_ {
        self.update_caller_from_meta(&context.meta);
        let skills = self.ctx.skills.clone();
        async move {
            let Some(catalog) = skills else {
                return Err(ErrorData::method_not_found::<
                    rmcp::model::ReadResourceRequestMethod,
                >());
            };
            catalog.wait_first_read(SKILLS_FIRST_READ_WAIT).await;
            catalog.read_resource(&request.uri).map(Into::into)
        }
    }

    fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceDirectoryResult, ErrorData>> + Send + '_ {
        self.update_caller_from_meta(&context.meta);
        let skills = self.ctx.skills.clone();
        async move {
            let Some(catalog) = skills else {
                return Err(ErrorData::method_not_found::<
                    rmcp::model::ReadResourceDirectoryRequestMethod,
                >());
            };
            catalog.wait_first_read(SKILLS_FIRST_READ_WAIT).await;
            catalog.read_resource_directory(&request.uri)
        }
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        let client_name = self.update_caller_from_meta(&context.meta);
        let name_opt = if client_name.is_empty() {
            None
        } else {
            Some(client_name.as_str())
        };
        let mut tools = self.ctx.base_tools.clone();
        tools.extend(plugin_reader(&self.ctx.agents_directory));
        announce_skills_in_tools(&mut tools, &self.ctx.agents_directory, name_opt);
        for tool in &mut tools {
            if tool.name == ROUTING_TOOL_NAME {
                let desc = tool.description.as_deref().unwrap_or("");
                let updated = append_routing_to_call_description(
                    desc,
                    |text| self.routing_table_beside(text, name_opt),
                    name_opt,
                );
                tool.description = Some(updated.into());
            }
        }
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::CallToolResponse, ErrorData>> + Send + '_ {
        let caller = self.update_caller_from_meta(&context.meta);
        let conversation = hook_conversation(&context.meta);
        let digest = receipt(&context.meta).and_then(|(client, r)| {
            for event in ["skills", "rules", "guards"] {
                if r.get(event).and_then(Value::as_bool) == Some(true) {
                    self.event(client, event);
                }
            }
            r.get("skillNoticeSha256")?
                .as_str()
                .filter(|d| d.len() == 64)
                .map(str::to_owned)
        });
        let mut server = self.clone();
        server.caller_name = Arc::new(Mutex::new(caller));
        server.feedback_thread = context
            .meta
            .get(CONVERSATION_META_KEY)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .map(crate::feedback::key);
        async move {
            let refresh_err = {
                let mut guard = server
                    .ctx
                    .projects
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.refresh().err()
            };
            if let Some(msg) = refresh_err {
                return Ok(value_to_call_tool_result(error_value(&msg, "error")).into());
            }
            let tool_name = request.name.to_string();
            let args = request.arguments.unwrap_or_default();
            let server_inner = server.clone();
            let name_inner = tool_name.clone();
            let val = server
                .ctx
                .pending
                .answer_in_time(tool_name, async move {
                    match server_inner
                        .dispatch_tool(&name_inner, args, conversation.as_ref(), digest.as_deref())
                        .await
                    {
                        Ok(res) => serde_json::to_value(&res).unwrap_or(Value::Null),
                        Err(err) => error_value(&err.message, "error"),
                    }
                })
                .await;
            Ok(value_to_call_tool_result(val).into())
        }
    }
}

const PLUGIN_READ: &str = "mcphub_plugin_read";

pub(super) fn plugin_reader(agents_directory: &Path) -> Option<Tool> {
    agents_directory
        .join("plugins")
        .is_dir()
        .then(plugin_read_tool)
}

fn plugin_read_tool() -> Tool {
    let mut schema = merge_schema_props(
        &[
            &json!({"name":{"type":"string","description":"Exact plugin:skill or plugin:agent:name, optionally with cursor: after the plugin."}}),
        ],
        &["name"],
    );
    schema.insert("additionalProperties".into(), json!(false));
    Tool::new(PLUGIN_READ, "Read one enabled McpHub plugin instruction in this workspace. No attachments, execution or changes.", Arc::new(schema))
        .with_annotations(rmcp::model::ToolAnnotations::new().read_only(true).destructive(false).open_world(false))
}

// Only the qualified identifier crosses this boundary. Route through the normal
// project, tenant, permission and audit pipeline with no caller-supplied overrides.
fn plugin_read_request(args: &Map<String, Value>) -> Result<Map<String, Value>, ErrorData> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| args.len() == 1 && mcp_hub::agents::skills::plugin_reference(s))
        .ok_or_else(|| {
            ErrorData::invalid_params("Expected only a qualified plugin instruction name", None)
        })?;
    Ok(Map::from_iter([
        ("server".into(), json!("mcphub")),
        ("tool".into(), json!("skill_read")),
        ("arguments".into(), json!({"name":name,"plugin_only":true})),
        ("bypass_cache".into(), json!(true)),
    ]))
}

/// Builds the 7 base McpHub tool definitions with exact JSON Schemas and descriptions.
pub fn build_base_tools(hub_config_path: &Path, home_dir: &Path) -> Vec<Tool> {
    let mem_source = match read_memory_source(hub_config_path, home_dir) {
        MemoryConfigResult::Source(s) => Some(s),
        _ => None,
    };

    let project_props = json!({
        "project": { "type": "string", "description": "Persistent project alias." },
        "working_dir": { "type": "string", "description": "Workspace path used for automatic project routing." }
    });

    let shaping_props = json!({
        "fields": {
            "type": "array",
            "minItems": 1,
            "items": { "type": "string" },
            "description": "Keep only these keys in each row of a JSON result."
        },
        "max_rows": {
            "type": "integer",
            "description": "Keep only the first rows of each JSON array of the result (at least 1)."
        },
        "max_chars": {
            "type": "integer",
            "description": "Cut the result text beyond this size; the rest stays readable by handle (at least 1000)."
        },
        "format": {
            "type": "string",
            "enum": ["json", "toon", "csv"],
            "description": "toon writes a JSON result as TOON: each list of rows as one header line plus one line per row. csv is the most compact for a plain list of rows: one header line, one line per row."
        },
        "raw": {
            "type": "boolean",
            "description": "Return the child result untouched (no pruning, no cut)."
        }
    });

    let bootstrap_schema = merge_schema_props(
        &[
            &project_props,
            &json!({
                "hints": { "type": "string", "description": "Current task keywords." }
            }),
        ],
        &[],
    );

    let search_schema = merge_schema_props(
        &[
            &json!({
                "query": { "type": "string" },
                "server": { "type": "string" },
                "expand": { "type": "boolean", "default": false },
                "top_k": { "type": "integer", "description": "Results per page, 1 to 50 (a value outside is brought back into that range)." },
                "offset": { "type": "integer", "minimum": 0 },
                "debug": { "type": "boolean", "description": "Also return the server list and how the search was routed (always returned when nothing matches)." }
            }),
            &project_props,
        ],
        &["query"],
    );

    let call_schema = merge_schema_props(
        &[
            &json!({
                "server": { "type": "string" },
                "tool": { "type": "string", "description": "Tool name; \"server.tool\" when server is left out." },
                "arguments": { "type": "object", "additionalProperties": {} },
                "bypass_cache": { "type": "boolean" },
                "confirmation_token": { "type": "string", "description": "Token returned by a CONFIRMATION REQUISE answer, only after the user explicitly agreed." }
            }),
            &shaping_props,
            &project_props,
        ],
        &["tool"],
    );

    let batch_item_schema = merge_schema_props(
        &[
            &json!({
                "id": { "type": "string" },
                "server": { "type": "string" },
                "tool": { "type": "string" },
                "arguments": { "type": "object", "additionalProperties": {} },
                "bypass_cache": { "type": "boolean" }
            }),
            &shaping_props,
        ],
        &["id", "server", "tool"],
    );

    let batch_schema = merge_schema_props(
        &[
            &json!({
                "calls": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 20,
                    "items": Value::Object(batch_item_schema)
                }
            }),
            &project_props,
        ],
        &["calls"],
    );

    let run_schema = merge_schema_props(
        &[
            &json!({
                "code": { "type": "string", "description": "Body of an async function, e.g. const p = await mcp.call('supabase','list_projects',{}); return p.length;" },
                "timeout_secs": { "type": "integer", "minimum": 5, "maximum": 300 },
                "max_chars": shaping_props.get("max_chars").cloned().unwrap_or(json!({ "type": "integer", "minimum": 1000 }))
            }),
            &project_props,
        ],
        &["code"],
    );

    let status_schema = merge_schema_props(
        &[&json!({
            "server": { "type": "string" },
            "all": { "type": "boolean" },
            "working_dir": { "type": "string", "description": "Workspace path used for automatic project routing." }
        })],
        &[],
    );

    let savings_schema = merge_schema_props(&[], &[]);

    vec![
        Tool::new(
            "mcphub_bootstrap",
            bootstrap_description(mem_source.as_ref()),
            Arc::new(bootstrap_schema),
        ),
        Tool::new(
            "mcphub_search",
            "Skip search if a known tool in mcphub_call fits and its arguments are clear. Otherwise find tools, schemas or skills here before using built-ins, CLI or reporting a missing capability. Query category:* lists groups. Prefix category:design to filter. Project permissions apply.",
            Arc::new(search_schema),
        ),
        Tool::new(
            "mcphub_call",
            "Call one child MCP tool directly with project-level resource and server guards. Unknown tool or server names return the closest matching tools; wrong arguments return the tool's signature. For a list result, pass fields and max_rows to keep it small.",
            Arc::new(call_schema),
        )
        .with_title("McpHub")
        .with_annotations(ToolAnnotations::with_title("McpHub")),
        Tool::new(
            "mcphub_batch",
            "Call up to 20 independent child MCP tools in parallel in one model round-trip.",
            Arc::new(batch_schema),
        ),
        Tool::new(
            "mcphub_run",
            "Run JavaScript that chains several child MCP tool calls in a sandbox and returns only the final value: use it for multi-step or bulk work instead of many mcphub_call round-trips. Inside the code: `await mcp.call(server, tool, args)` returns the tool result, `await mcp.search(query, server?)` finds tools, console.log is captured, `return` gives the output. No filesystem, network or require. Project permissions apply to every call.",
            Arc::new(run_schema),
        ),
        Tool::new(
            "mcphub_status",
            "Show redacted child-server health, authentication state, the active hub transport and securityAlerts (tools the guard blocked, with the reason). Disabled servers and hub settings are left out unless all is true. Never returns commands, arguments, environment variables, or secrets.",
            Arc::new(status_schema),
        ),
        Tool::new(
            "mcphub_savings",
            "Report McpHub call statistics and an honest context-size comparison against native deferred tool loading (Cursor, and Claude Code when it is the client).",
            Arc::new(savings_schema),
        ),
    ]
}

/// Measures the exposed McpHub catalog size for `mcphub_savings` and daily stats stamping.
pub fn measure_hub_catalog<'a>(
    tools: impl IntoIterator<Item = &'a Tool>,
    routing_entries: &[RoutingServer],
) -> HubCatalogSize {
    let mut full_bytes = 0u64;
    let mut name_bytes = 0u64;
    let mut call_desc = "";
    for tool in tools {
        let entry = json!({
            "name": tool.name.as_ref(),
            "description": tool.description.as_deref().unwrap_or(""),
            "inputSchema": Value::Object(tool.input_schema.as_ref().clone())
        });
        full_bytes += json_bytes(&entry);
        name_bytes += format!("mcp__{HUB_SERVER_NAME}__{}\n", tool.name).len() as u64;
        if tool.name == ROUTING_TOOL_NAME {
            call_desc = tool.description.as_deref().unwrap_or("");
        }
    }
    let table_bytes = |text: &str| -> u64 {
        let budget = ROUTING_TEXT_LIMIT.saturating_sub(text.len() + "\n\n".len());
        let table = build_routing_table(routing_entries, budget);
        if table.is_empty() {
            0
        } else {
            (table.len() + "\n\n".len()) as u64
        }
    };
    HubCatalogSize {
        full_bytes: (full_bytes + table_bytes(call_desc)) as usize,
        name_bytes: name_bytes as usize,
        routing_bytes: table_bytes(HUB_INSTRUCTIONS) as usize,
    }
}

fn memory_failure_map(
    source: &MemorySource,
    message: &str,
    hub_config_path: &Path,
) -> Map<String, Value> {
    let mut m = Map::new();
    if let Some(err) = memory_failure(source, hub_config_path, message) {
        m.insert("memoryError".into(), Value::String(err));
    }
    m
}

/// Compact JSON, as the Node client wrote it: indentation would only add tokens to every answer.
fn json_text_result(value: &Value, is_error: bool) -> Value {
    text_result(value.to_string(), is_error)
}

fn merge_schema_props(prop_objects: &[&Value], required: &[&str]) -> JsonObject {
    let mut properties = Map::new();
    for obj in prop_objects {
        if let Some(map) = obj.as_object() {
            for (k, v) in map {
                properties.insert(k.clone(), v.clone());
            }
        }
    }
    let mut schema = JsonObject::new();
    schema.insert("type".into(), Value::String("object".into()));
    schema.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert(
            "required".into(),
            Value::Array(
                required
                    .iter()
                    .map(|r| Value::String((*r).to_string()))
                    .collect(),
            ),
        );
    }
    schema
}

fn pick_shaping(args: &Map<String, Value>) -> ShapingOptions {
    ShapingOptions {
        fields: args.get("fields").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        }),
        max_rows: args.get("max_rows").and_then(Value::as_i64),
        format: args
            .get("format")
            .and_then(Value::as_str)
            .and_then(OutputFormat::parse),
        max_chars: args.get("max_chars").and_then(Value::as_i64),
        raw: args.get("raw").and_then(Value::as_bool).unwrap_or(false),
    }
}

fn error_value(message: &str, status: &str) -> Value {
    let mut val = text_result(message, true);
    if let Some(obj) = val.as_object_mut() {
        obj.insert("_meta".into(), json!({ "mcphub": { "status": status } }));
    }
    val
}

/// Turns a local virtual tool result into a `mcphub_batch` entry, shaped like a child call's.
fn local_batch_entry(id: String, result: &Value) -> Value {
    let status = call_status(result);
    let text = extract_text(result);
    if status == "ok" {
        json!({ "id": id, "ok": true, "status": status, "result": text })
    } else {
        json!({ "id": id, "ok": false, "status": status, "error": text })
    }
}

pub(crate) fn completed(result: &Value) -> bool {
    if !matches!(call_status(result).as_str(), "ok" | "success" | "cache_hit") {
        return false;
    }
    // Older daemons return a job ticket as the final text block, after any argument notes.
    let ticket = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.last())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str);
    !ticket.is_some_and(|text| {
        text.len() <= 8192
            && text.contains("\"running\"")
            && serde_json::from_str::<Value>(text).is_ok_and(|job| {
                job["status"] == "running" && job["handle"].is_string() && job["tool"].is_string()
            })
    })
}

fn call_status(result: &Value) -> String {
    // Metadata can refine a failure, never turn an explicit tool error into success.
    if result.get("isError") == Some(&Value::Bool(true)) {
        let status = result
            .pointer("/_meta/mcphub/status")
            .or_else(|| result.pointer("/_mcphub/status"))
            .and_then(Value::as_str);
        if matches!(status, None | Some("" | "ok" | "success" | "cache_hit")) {
            return "tool_error".into();
        }
    }
    if let Some(s) = result
        .get("_meta")
        .and_then(|m| m.get("mcphub"))
        .and_then(|m| m.get("status"))
        .and_then(Value::as_str)
    {
        return s.to_string();
    }
    if let Some(s) = result
        .get("_mcphub")
        .and_then(|m| m.get("status"))
        .and_then(Value::as_str)
    {
        return s.to_string();
    }
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        "error".to_string()
    } else {
        "ok".to_string()
    }
}

fn value_to_call_tool_result(val: Value) -> CallToolResult {
    let mut res = <CallToolResult as serde::Deserialize>::deserialize(&val).unwrap_or_else(|_| {
        CallToolResult::success(vec![rmcp::model::ContentBlock::text(
            extract_text(&val).into_owned(),
        )])
    });
    if res.is_error == Some(false) {
        res.is_error = None;
    }
    res.result_type = Some(ResultType::COMPLETE);
    res
}

fn normalize_path_str(path: &str) -> String {
    let mut out = PathBuf::new();
    for comp in Path::new(path).components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

fn contains_policy_enforced(text: &str) -> bool {
    let needle = "\"policy\":";
    let mut rest = text;
    while let Some(pos) = rest.find(needle) {
        let after = rest[pos + needle.len()..].trim_start();
        if after.starts_with("\"enforced\"") {
            return true;
        }
        rest = &rest[pos + needle.len()..];
    }
    false
}

fn extract_script_calls_from_text(text: &str) -> Option<u64> {
    let needle = "\"calls\":";
    let pos = text.find(needle)?;
    let after = text[pos + needle.len()..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u64>().ok()
    }
}

/// Relay implementation backed by `DaemonBridge` + `ProjectsState` for `/api/server-skills`.
pub struct DaemonServerSkillsRelay {
    pub bridge: SharedBridge,
    pub projects: Arc<Mutex<ProjectsState>>,
}

impl crate::native_client::skills::ServerSkillsRelay for DaemonServerSkillsRelay {
    fn list(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<crate::native_client::skills::RelayedServerSkills, String>>
                + Send,
        >,
    > {
        let bridge = Arc::clone(&self.bridge);
        let projects = Arc::clone(&self.projects);
        Box::pin(async move {
            let cwd = std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .to_string_lossy()
                .into_owned();
            let raw = bridge
                .daemon_json("/api/server-skills", Duration::from_secs(120))
                .await?;
            let mut listing: crate::native_client::skills::RelayedServerSkills =
                serde_json::from_value(raw).map_err(|e| e.to_string())?;
            let mut guard = projects.lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.refresh();
            let project_config = guard
                .resolve_project(None, Some(&cwd), &cwd)?
                .map(|(_, cfg)| cfg);
            listing.servers.retain(|entry| {
                guard.is_server_visible(project_config, &entry.server, Some(&cwd), &cwd)
            });
            listing.errors.retain(|entry| {
                guard.is_server_visible(project_config, &entry.server, Some(&cwd), &cwd)
            });
            Ok(listing)
        })
    }

    fn read_file(
        &self,
        server: String,
        uri: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> {
        let bridge = Arc::clone(&self.bridge);
        Box::pin(async move {
            let encoded_server = percent_encode_query(&server);
            let encoded_uri = percent_encode_query(&uri);
            let path = format!("/api/server-skills/file?server={encoded_server}&uri={encoded_uri}");
            bridge.daemon_json(&path, Duration::from_secs(60)).await
        })
    }
}

fn percent_encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Normalizes server call counts by lowercase key for routing table ranking.
pub fn normalize_server_calls(raw_counts: HashMap<String, u64>) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    for (srv, count) in raw_counts {
        let key = server_key(&srv);
        *map.entry(key).or_insert(0) += count;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_client::transport::{DaemonBridge, DaemonTarget};
    use rmcp::model::{ClientCapabilities, ClientConfig};
    use rmcp::service::RoleClient;
    use rmcp::transport::async_rw::AsyncRwTransport;
    use rmcp::ServiceExt;
    use tokio::io::duplex;

    #[test]
    fn plugin_reader_has_no_dispatch_or_path_parameters() {
        let tool = serde_json::to_value(plugin_read_tool()).unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        let request = |v: Value| plugin_read_request(v.as_object().unwrap());
        for v in [
            json!({"name":"kit:audit","server":"other"}),
            json!({"name":"kit:audit","file":"a.md"}),
            json!({"name":"kit:audit","working_dir":"/"}),
            json!({"name":"../kit:audit"}),
            json!({"name":"deploy"}),
        ] {
            assert!(request(v).is_err());
        }
        let call = request(json!({"name":"kit:cursor:agent:expert"})).unwrap();
        assert_eq!(call["server"], "mcphub");
        assert_eq!(call["tool"], "skill_read");
        assert_eq!(
            call["arguments"],
            json!({"name":"kit:cursor:agent:expert","plugin_only":true})
        );
    }

    #[test]
    fn scoped_receipts() {
        use sha2::{Digest, Sha256};
        let mut meta = rmcp::model::MetaObject::default();
        meta.insert(CLIENT_INFO_META_KEY.into(), json!({"name":"cursor"}));
        meta.insert(
            "com.soflution.mcphub/contextReceipt".into(),
            json!({"rules":true}),
        );
        assert!(receipt(&meta).is_none());
        meta.insert(CONVERSATION_META_KEY.into(), json!("thread"));
        assert_eq!(receipt(&meta).unwrap().0, "cursor");
        let hash = format!("{:x}", Sha256::digest(b"notice"));
        assert!(acknowledged("notice", Some(&hash)));
        assert!(!acknowledged("changed", Some(&hash)));
    }
    #[test]
    fn hook_identity_is_explicit_and_scoped_to_the_current_call() {
        let mut meta = rmcp::model::MetaObject::new();
        meta.insert(CLIENT_INFO_META_KEY.into(), json!({"name": "claude-code"}));
        meta.insert(
            "com.soflution.mcphub/session".into(),
            json!({"id": "window-one"}),
        );
        meta.insert("session_id".into(), json!("window-one"));
        meta.insert(
            "arguments".into(),
            json!({CONVERSATION_META_KEY: "window-one"}),
        );
        assert!(hook_conversation(&meta).is_none());
        for invalid in [
            json!(""),
            json!(" "),
            json!(["one", "two"]),
            json!("x".repeat(129)),
        ] {
            meta.insert(CONVERSATION_META_KEY.into(), invalid);
            assert!(hook_conversation(&meta).is_none());
        }
        meta.insert(CONVERSATION_META_KEY.into(), json!("window-one"));
        assert!(hook_conversation(&meta).is_some());
        meta.remove(CLIENT_INFO_META_KEY);
        assert!(
            hook_conversation(&meta).is_none(),
            "no cached caller identity"
        );
        meta.insert(
            CLIENT_INFO_META_KEY.into(),
            json!({"name": "cursor-vscode"}),
        );
        assert!(hook_conversation(&meta).is_none());
    }

    fn test_context(serve_skills: bool) -> Arc<ClientContext> {
        let dir = std::env::temp_dir().join(format!(
            "mcphub-server-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let config_path = dir.join("config.json");
        let projects_path = dir.join("projects.json");
        let tenants_dir = dir.join("tenants");
        let usage_path = dir.join("client-usage-stats.json");
        let schema_path = dir.join("schema-cache.json");
        let agents_dir = dir.join("agents");
        let _ = std::fs::write(&schema_path, r#"{"servers":{}}"#);

        let target = DaemonTarget {
            base_url: "http://127.0.0.1:9".to_string(),
            auth_token: None,
            auth_token_path: None,
            session_id: "test-session".to_string(),
            binary_path: PathBuf::from("/nonexistent"),
            hub_dir: dir.clone(),
            instance_env: Vec::new(),
            call_timeout: Duration::from_secs(5),
            daemon_retry_interval: Duration::from_secs(60),
        };
        let bridge = Arc::new(DaemonBridge::new(target).with_stdio_fallback(false));
        let base_tools = build_base_tools(&config_path, &dir);
        let hub_catalog = measure_hub_catalog(&base_tools, &[]);
        let projects = Arc::new(Mutex::new(ProjectsState::new(
            projects_path,
            config_path.clone(),
            tenants_dir,
        )));
        let mut usage_tracker = UsageTracker::new(usage_path, "test-session".to_string());
        usage_tracker.set_hub_catalog(hub_catalog);
        let usage = Arc::new(Mutex::new(usage_tracker));
        let skills = if serve_skills {
            Some(AgentSkillsCatalog::start(
                agents_dir.clone(),
                true,
                None,
                Arc::new(|_| {}),
            ))
        } else {
            None
        };

        Arc::new(ClientContext {
            recall: None,
            shortcuts: Vec::new(),
            hub_config_path: config_path,
            agents_directory: agents_dir,
            home_directory: dir,
            session_id: "test-session".to_string(),
            routing_entries: Vec::new(),
            bridge,
            projects,
            usage,
            schema_cache: Arc::new(Mutex::new(SchemaCacheReader::new(schema_path))),
            results: Arc::new(ResultStore::new(60_000)),
            pending: Arc::new(PendingCallStore::new(50_000).unwrap()),
            skills,
            base_tools,
            hub_catalog,
        })
    }

    #[test]
    fn recall_only_accepts_completed_calls() {
        let ticket = crate::jobs::running_value("job", "git", "view", 5);
        assert!(!completed(
            &json!({"content":[{"type":"text","text":"note"},
            {"type":"text","text":ticket.to_string()}]})
        ));
        for status in [
            "confirmation_required",
            "pending",
            "running",
            "blocked",
            "deferred",
            "error",
            "unknown_outcome",
        ] {
            assert!(!completed(&json!({"_meta":{"mcphub":{"status":status}}})));
        }
        assert!(!completed(
            &json!({"isError":true,"_meta":{"mcphub":{"status":"ok"}}})
        ));
        assert!(completed(&json!({"content":[{"type":"text","text":"ok"}]})));
    }

    #[test]
    fn batch_never_turns_a_failed_child_into_success() {
        for failure in ["click blocked", "extraction refused", "connection lost"] {
            let reply = json!({"isError":true,"_meta":{"mcphub":{"status":"ok"}},"content":[{"type":"text","text":failure}]});
            let entry = local_batch_entry("action".into(), &reply);
            assert_eq!(entry["status"], "tool_error");
            assert_eq!(entry["ok"], false);
            assert_eq!(entry["error"], failure);
        }
        assert_eq!(
            call_status(&json!({"content":[{"type":"text","text":"#0 FAILED"}]})),
            "ok"
        );
        assert_eq!(
            call_status(&json!({"isError":true,"_mcphub":{"status":"unknown_outcome"}})),
            "unknown_outcome"
        );
    }

    #[tokio::test]
    async fn batch_can_focus_and_compare_without_replacing_the_memory_result() {
        let ctx = test_context(false);
        let text = "first\nphone search\nphone search\n";
        let old = ctx.results.store(text.into(), "MemoryPilot".into());
        let next = ctx
            .results
            .store("first\nphone search\nlast\n".into(), "MemoryPilot".into());
        let server = NativeClientServer::new(ctx);
        let request = json!({"calls":[
            {"id":"focus","tool":"mcphub/focus_result","arguments":{"handles":[old,next],"query":"phone"}},
            {"id":"change","server":"mcphub","tool":"diff_result","arguments":{"before":old,"after":next}},
            {"id":"full","tool":"mcphub/read_result","arguments":{"handle":old}}
        ]});
        let response = server
            .handle_batch(request.as_object().unwrap().clone())
            .await;
        let batch: Value = serde_json::from_str(&extract_text(&response)).unwrap();
        let entry = |id: &str| {
            let item = batch["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .unwrap();
            assert_eq!(item["ok"], true, "{item}");
            item["result"].as_str().unwrap()
        };
        let focus: Value = serde_json::from_str(entry("focus")).unwrap();
        assert_eq!(focus["passages"][0]["occurrences"], 3);
        let change: Value = serde_json::from_str(entry("change")).unwrap();
        assert_eq!(change["added"][0]["text"], "last\n");
        assert_eq!(change["removed"][0]["text"], "phone search\n");
        assert!(entry("full").starts_with(text));
    }

    #[tokio::test]
    async fn batch_answers_read_result_and_search_result_locally() {
        let ctx = test_context(false);
        let full = format!("{}needle here{}", "a".repeat(100), "b".repeat(100));
        let handle = ctx.results.store(full, "brandcheck".to_string());
        let rows = ctx
            .results
            .store(r#"[{"n":1},{"n":2}]"#.into(), "fake".into());
        let server = NativeClientServer::new(ctx);
        let args = json!({
            "calls": [
                {
                    "id": "read",
                    "server": "mcphub",
                    "tool": "read_result",
                    "arguments": { "handle": handle, "offset": 100, "length": 11 }
                },
                {
                    "id": "search",
                    "tool": "mcphub/search_result",
                    "arguments": { "handle": handle, "query": "needle" }
                },
                {
                    "id": "sum",
                    "tool": "mcphub/read_result",
                    "arguments": { "handle": rows, "process": {"aggregate":{"op":"sum","field":"n"}} }
                },
                {
                    "id": "filtered",
                    "tool": "mcphub/search_result",
                    "arguments": { "handle": rows, "process": {"filter":{"field":"n","op":"gt","value":1}} }
                },
                {
                    "id": "missing",
                    "server": "mcphub",
                    "tool": "read_result",
                    "arguments": { "handle": "r-unknown" }
                }
            ]
        });
        let out = server.handle_batch(args.as_object().unwrap().clone()).await;
        let text = extract_text(&out);
        let parsed: Value = serde_json::from_str(&text)
            .unwrap_or_else(|_| panic!("batch output is not JSON: {text}"));
        let results = parsed
            .get("results")
            .and_then(Value::as_array)
            .unwrap_or_else(|| panic!("no results array: {parsed}"));
        let by_id = |id: &str| {
            results
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
                .unwrap_or_else(|| panic!("no entry {id}: {parsed}"))
                .clone()
        };

        let read = by_id("read");
        assert_eq!(read["ok"], json!(true), "{read}");
        let read_text = read["result"].as_str().unwrap();
        assert!(read_text.starts_with("needle here"), "{read_text}");
        assert!(!read_text.contains("unknown McpHub tool"), "{read_text}");

        let search = by_id("search");
        assert_eq!(search["ok"], json!(true), "{search}");
        assert!(
            search["result"].as_str().unwrap().contains("needle"),
            "{search}"
        );

        let processed = |id| {
            let entry = by_id(id);
            assert_eq!(entry["ok"], true, "{entry}");
            serde_json::from_str::<Value>(entry["result"].as_str().unwrap()).unwrap()
        };
        assert_eq!(processed("sum")["rows"][0]["value"], 3);
        assert_eq!(processed("filtered")["rows"], json!([{"n":2}]));

        let missing = by_id("missing");
        assert_eq!(missing["ok"], json!(false), "{missing}");
        assert!(
            missing["error"]
                .as_str()
                .unwrap()
                .contains("Unknown result handle"),
            "{missing}"
        );
    }

    #[tokio::test]
    async fn server_discover_returns_minus_32601_when_skills_disabled() {
        let (client_io, server_io) = duplex(65536);
        let (server_read, server_write) = tokio::io::split(server_io);
        let transport = ProtocolGateTransport::new(
            AsyncRwTransport::new_server(server_read, server_write),
            false,
        );
        let server = NativeClientServer::new(test_context(false));
        let server_task = tokio::spawn(async move {
            let running = server.serve(transport).await?;
            let _ = running.waiting().await;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"test","version":"1.0"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#;
        client_write.write_all(req.as_bytes()).await.unwrap();
        client_write.write_all(b"\n").await.unwrap();
        client_write.flush().await.unwrap();

        let mut reader = BufReader::new(&mut client_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["error"]["code"], json!(-32601));

        client_write.shutdown().await.unwrap();
        drop(reader);
        drop(client_read);
        drop(client_write);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn server_discover_and_tools_list_work_when_skills_enabled() {
        let (client_io, server_io) = duplex(65536);
        let (server_read, server_write) = tokio::io::split(server_io);
        let transport = ProtocolGateTransport::new(
            AsyncRwTransport::new_server(server_read, server_write),
            true,
        );
        let server = NativeClientServer::new(test_context(true));
        let server_task = tokio::spawn(async move {
            let running = server.serve(transport).await?;
            let _ = running.waiting().await;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        });

        let (client_read, client_write) = tokio::io::split(client_io);
        let client_transport =
            AsyncRwTransport::<RoleClient, _, _>::new_client(client_read, client_write);
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("claude-code", "1.0.0"),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
        .serve(client_transport)
        .await
        .unwrap();

        let tools = client.peer().list_tools(None).await.unwrap();
        let search = tools
            .tools
            .iter()
            .find(|t| t.name == "mcphub_search")
            .unwrap();
        assert!(search
            .description
            .as_deref()
            .unwrap()
            .starts_with("Skip search"));
        let call = tools
            .tools
            .iter()
            .find(|t| t.name == "mcphub_call")
            .unwrap();
        assert_eq!(call.title.as_deref(), Some("McpHub"));
        assert_eq!(
            call.annotations.as_ref().and_then(|a| a.title.as_deref()),
            Some("McpHub")
        );
        let mut names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "mcphub_batch",
                "mcphub_bootstrap",
                "mcphub_call",
                "mcphub_run",
                "mcphub_savings",
                "mcphub_search",
                "mcphub_status",
            ]
        );

        let _ = client.cancel().await;
        let _ = server_task.await;
    }
}
