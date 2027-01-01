//! ACP-first client (`AcpClient`) driving `agent-client-protocol` JSON-RPC 2.0
//! directly over `cadre-sandbox::Sandbox::spawn()` (`ConfinedChild` `stdin`/`stdout` pipes).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, ContentBlock, EnvVariable, HttpHeader, Implementation,
    InitializeRequest, McpServer, McpServerHttp, McpServerStdio, NewSessionRequest,
    PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigOptionValue, SessionId, SessionNotification,
    SessionUpdate, SetSessionConfigOptionRequest, StopReason, SystemPrompt, SystemPromptMode,
    TextContent, ToolCallStatus, ToolCallUpdate, ToolKind,
};
use agent_client_protocol::{
    ByteStreams, Client, JsonRpcRequest, JsonRpcResponse, on_receive_notification,
    on_receive_request,
};
use cadre_sandbox::{BoundedTailBuffer, NetworkPolicy, ScratchFile, SpawnRequest, TimeoutPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::error::AgentError;
use crate::transient::{TransientFailureDetail, classify_error_kind, parse_plain_text_token_usage};
use crate::types::{
    AdapterRuntime, AgentEffort, AgentErrorDetail, AgentErrorKind, AgentEvent, AgentRequest,
    AgentResponse, AgentRunStatus, AgentToolCallSummary, McpServerSpec, ModelTokenCounts,
    PreparedLaunch, RawStream, TokenUsage, ToolPolicy, UsageStatus,
};
use crate::usage::{UsageEvidence, accumulate_turn_usage, build_token_usage, read_counters};

/// Maximum stderr tail retained per ACP invocation.
const STDERR_TAIL_BYTES: usize = 256 * 1024;

/// Grace window to wait for an agent to reply `StopReason::Cancelled` after
/// sending `session/cancel`, before escalating to `ConfinedChild::cancel()` (SIGTERM).
const CANCEL_GRACE: Duration = Duration::from_millis(500);

/// Grace window to wait for an ACP server process to exit after closing stdin (EOF)
/// before terminating it cleanly.
const EOF_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// `AsyncRead` wrapper that notifies `ProgressHandle::note_activity()` whenever
/// non-empty bytes are read from ACP stdout so active protocol traffic does not
/// falsely trip the `inactivity` timeout while still requiring progress events
/// to reset the `progress` timeout.
struct ActivityTrackingReader<R> {
    inner: R,
    progress: cadre_sandbox::ProgressHandle,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for ActivityTrackingReader<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &poll
            && buf.filled().len() > before
        {
            self.progress.note_activity();
        }
        poll
    }
}

/// Drop guard that cancels the spawned `ConfinedChild` if `AcpClient::execute`
/// is dropped mid-flight before reaping completes.
struct ChildDropCancelGuard {
    progress: cadre_sandbox::ProgressHandle,
    disarmed: bool,
}

impl ChildDropCancelGuard {
    const fn new(progress: cadre_sandbox::ProgressHandle) -> Self {
        Self {
            progress,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for ChildDropCancelGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.progress
                .cancel(Some("ACP invocation dropped".to_owned()));
        }
    }
}

/// Race a pre-prompt ACP RPC future against cooperative cancellation.
/// Returns `Ok(None)` if cancelled (after escalating to `progress.cancel(reason)`).
async fn race_with_cancel<T, F>(
    fut: F,
    cancel_rx: &mut tokio::sync::watch::Receiver<Option<String>>,
    progress: &cadre_sandbox::ProgressHandle,
) -> Result<Option<T>, agent_client_protocol::Error>
where
    F: std::future::Future<Output = Result<T, agent_client_protocol::Error>>,
{
    if let Some(reason) = cancel_rx.borrow().clone() {
        progress.cancel(Some(reason));
        return Ok(None);
    }
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            res = &mut fut => return res.map(Some),
            changed = cancel_rx.changed() => {
                if changed.is_ok() {
                    if let Some(reason) = cancel_rx.borrow().clone() {
                        progress.cancel(Some(reason));
                        return Ok(None);
                    }
                } else {
                    return fut.await.map(Some);
                }
            }
        }
    }
}

/// Custom `session/prompt` request/response wrapper that preserves both ACP v1
/// `stopReason` / `_meta` and the `usage` object returned directly on `PromptResponse`
/// by Copilot, Antigravity, and `DeepSeek` ACP servers.
#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "session/prompt", response = AcpPromptResponse)]
#[serde(rename_all = "camelCase")]
struct AcpPromptRequest {
    session_id: SessionId,
    prompt: Vec<ContentBlock>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    meta: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
struct AcpPromptResponse {
    stop_reason: StopReason,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(rename = "_meta", default)]
    meta: Option<Map<String, Value>>,
}

/// Strategy for delivering `AgentRequest::system_prompt` to an ACP agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SystemPromptDelivery {
    /// Use native `NewSessionRequest.systemPrompt` if advertised, else prepend to prompt.
    #[default]
    AutoOrPrepend,
    /// Inject into `_meta.antigravity.systemPrompt.append` on `session/new`.
    AntigravityMetaAppend,
    /// Always prepend to the user prompt text.
    PrependToPrompt,
}

/// Launch specification handed to [`AcpClient::execute`].
#[derive(Debug, Clone)]
pub struct AcpLaunchConfig {
    /// Logical adapter name (e.g. `"copilot"`, `"antigravity"`, `"deepseek"`, `"acp"`).
    pub adapter_name: String,
    /// Executable command to spawn via `Sandbox::spawn()`.
    pub command: String,
    /// Command-line arguments.
    pub args: Vec<String>,
    /// Environment variable overrides.
    pub env: BTreeMap<String, Option<String>>,
    /// Scratch files seeded into sandbox scratch `HOME` (`0o600`).
    pub scratch_files: Vec<ScratchFile>,
    /// Extra read-only roots granted inside OS confinement.
    pub extra_readable_roots: Vec<PathBuf>,
    /// Whether to allow arbitrary local loopback connections in `NetworkPolicy::Online`.
    pub allow_local_loopback: bool,
    /// Default model when `request.model` is unset.
    pub default_model: Option<String>,
    /// Default effort when `request.effort` is unset.
    pub default_effort: Option<AgentEffort>,
    /// Optional default `contextTier` config option value.
    pub default_context_tier: Option<String>,
    /// Static `_meta` object merged into `session/new` params (e.g. `github.com/copilot.interactive = false`).
    pub session_meta: Map<String, Value>,
    /// How `request.system_prompt` should be forwarded.
    pub system_prompt_delivery: SystemPromptDelivery,
    /// Default timeout policy when `request.timeout` is omitted.
    pub default_timeout: Option<TimeoutPolicy>,
    /// Never fall back to heuristic plain-text token usage parsing.
    pub structured_usage_only: bool,
}

impl AcpLaunchConfig {
    /// Build a [`PreparedLaunch`] snapshot for `request` without spawning a subprocess.
    pub fn to_prepared_launch(
        &self,
        request: &AgentRequest,
        mcp_loopback_ports: Vec<u16>,
    ) -> PreparedLaunch {
        let mut readable = Vec::new();
        if let Some(ref fs) = request.filesystem {
            readable.extend(fs.readable_roots.iter().cloned());
            readable.extend(fs.add_dirs.iter().cloned());
        }
        readable.extend(self.extra_readable_roots.iter().cloned());

        let mut merged_env = self.env.clone();
        for (k, v) in &request.env {
            merged_env.insert(k.clone(), v.clone());
        }

        PreparedLaunch {
            adapter: self.adapter_name.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            cwd: request.cwd.clone(),
            allowed_loopback_ports: mcp_loopback_ports,
            allow_local_loopback: self.allow_local_loopback,
            env: merged_env,
            writable_roots: request
                .filesystem
                .as_ref()
                .and_then(|fs| fs.writable_roots.clone()),
            readable_roots: readable,
            scratch_files: self.scratch_files.clone(),
            timeout: request.timeout.or(self.default_timeout),
        }
    }
}

/// Evaluate whether an ACP `session/request_permission` tool call is permitted
/// under `policy`.
pub fn evaluate_tool_permission(policy: &ToolPolicy, tool_call: &ToolCallUpdate) -> bool {
    let kind = tool_call.fields.kind;
    let name = tool_call
        .fields
        .name
        .as_deref()
        .or(tool_call.fields.title.as_deref())
        .unwrap_or("");
    let title = tool_call.fields.title.as_deref().unwrap_or("");
    let combined_lower = format!("{name} {title}").to_ascii_lowercase();

    // 1. Explicit deny list always wins.
    if let Some(ref deny) = policy.deny {
        for rule in deny {
            if matches_tool_rule(rule, name, title, kind) {
                return false;
            }
        }
    }

    // 2. Semantic capability gates (shell / write / delegate).
    if !policy.shell_allowed() && is_shell_tool(kind, &combined_lower) {
        return false;
    }
    if !policy.write_allowed() && is_write_tool(kind, &combined_lower) {
        return false;
    }
    if !policy.delegate_allowed() && is_delegate_tool(&combined_lower) {
        return false;
    }

    // 3. Explicit allowlist (when present, tool must match at least one allow rule;
    //    `Some(vec![])` denies all tools, while `None` leaves tools unrestricted).
    if let Some(ref allow) = policy.allow {
        return allow
            .iter()
            .any(|rule| matches_tool_rule(rule, name, title, kind));
    }

    true
}

fn is_shell_tool(kind: Option<ToolKind>, lower: &str) -> bool {
    if matches!(kind, Some(ToolKind::Execute)) {
        return true;
    }
    [
        "shell",
        "bash",
        "pwsh",
        "powershell",
        "run_command",
        "exec_command",
        "terminal",
        "execute",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_write_tool(kind: Option<ToolKind>, lower: &str) -> bool {
    if matches!(
        kind,
        Some(ToolKind::Edit | ToolKind::Delete | ToolKind::Move)
    ) {
        return true;
    }
    [
        "write_file",
        "edit_file",
        "delete_file",
        "delete_directory",
        "replace_file",
        "apply_patch",
        "notebook_edit",
        "file_change",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_delegate_tool(lower: &str) -> bool {
    [
        "subagent",
        "delegate",
        "spawn_agent",
        "invoke_subagent",
        "run_workflow",
        "swarm",
        "agent_team",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
        || lower.split_whitespace().any(|tok| tok == "task")
}

fn matches_tool_rule(rule: &str, name: &str, title: &str, kind: Option<ToolKind>) -> bool {
    let r = rule.trim().to_ascii_lowercase();
    if r.is_empty() {
        return false;
    }
    if r == "*" {
        return true;
    }
    let name_lower = name.to_ascii_lowercase();
    let title_lower = title.to_ascii_lowercase();

    // Semantic category shortcuts matching Copilot/CADRE conventions (`read`, `write`, `shell`).
    match r.as_str() {
        "read" => {
            if matches!(kind, Some(ToolKind::Read | ToolKind::Search)) {
                return true;
            }
        }
        "write" => {
            if is_write_tool(kind, &format!("{name_lower} {title_lower}")) {
                return true;
            }
        }
        "shell" if is_shell_tool(kind, &format!("{name_lower} {title_lower}")) => {
            return true;
        }
        _ => {}
    }

    if let Some(prefix) = r.strip_suffix('*') {
        return name_lower.starts_with(prefix) || title_lower.starts_with(prefix);
    }

    name_lower == r
        || title_lower == r
        || name_lower.starts_with(&format!("{r} "))
        || title_lower.starts_with(&format!("{r} "))
}

fn convert_mcp_servers(servers: &BTreeMap<String, McpServerSpec>) -> Vec<McpServer> {
    servers
        .iter()
        .map(|(name, spec)| match spec {
            McpServerSpec::Stdio {
                command, args, env, ..
            } => {
                let env_vars = env
                    .iter()
                    .map(|(k, v)| EnvVariable::new(k.clone(), v.clone()))
                    .collect();
                McpServer::Stdio(
                    McpServerStdio::new(name.clone(), PathBuf::from(command))
                        .args(args.clone())
                        .env(env_vars),
                )
            }
            McpServerSpec::Http { url, headers } => {
                let hdrs = headers
                    .iter()
                    .map(|(k, v)| HttpHeader::new(k.clone(), v.clone()))
                    .collect();
                McpServer::Http(McpServerHttp::new(name.clone(), url.clone()).headers(hdrs))
            }
        })
        .collect()
}

fn content_block_text(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::Text(tc) => Some(tc.text.as_str()),
        _ => None,
    }
}

fn extract_vendor_meta_usage(
    meta: Option<&Map<String, Value>>,
    observed_model: &mut Option<String>,
    cost_usd: &mut Option<f64>,
    provider_meta: &mut BTreeMap<String, Value>,
    by_model_usage: &mut BTreeMap<String, UsageEvidence>,
) {
    let Some(meta) = meta else {
        return;
    };

    // GitHub Copilot `_meta["github.com/copilot"]`:
    //   { "premiumRequests": 1, "assistant.usage": { "model": "gpt-5", "cost": 0.0042, ... } }
    if let Some(copilot_meta) = meta.get("github.com/copilot").and_then(Value::as_object) {
        if let Some(pr) = copilot_meta.get("premiumRequests") {
            provider_meta.insert("premiumRequests".to_owned(), pr.clone());
        }
        if let Some(au) = copilot_meta
            .get("assistant.usage")
            .and_then(Value::as_object)
        {
            if let Some(m) = au
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                *observed_model = Some(m.to_owned());
                let ev = read_counters(&Value::Object(au.clone()), false);
                if ev.has_counters() {
                    by_model_usage
                        .entry(m.to_owned())
                        .or_default()
                        .accumulate(&ev);
                }
            }
            if let Some(c) = au
                .get("cost")
                .or_else(|| au.get("costUsd"))
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0)
            {
                *cost_usd = Some(cost_usd.unwrap_or(0.0) + c);
            }
        }
    }

    // Antigravity `_meta["antigravity"]["turnUsage"]`:
    //   { "model": "gemini-2.5-pro", "turns": 1, ... }
    if let Some(agy_meta) = meta.get("antigravity").and_then(Value::as_object)
        && let Some(tu) = agy_meta.get("turnUsage").and_then(Value::as_object)
    {
        provider_meta.insert("turnUsage".to_owned(), Value::Object(tu.clone()));
        if let Some(m) = tu
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *observed_model = Some(m.to_owned());
            let ev = read_counters(&Value::Object(tu.clone()), false);
            if ev.has_counters() {
                by_model_usage
                    .entry(m.to_owned())
                    .or_default()
                    .accumulate(&ev);
            }
        }
        if let Some(c) = tu
            .get("costUsd")
            .or_else(|| tu.get("totalCostUsd"))
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
        {
            *cost_usd = Some(c);
        }
    }
}

#[derive(Default)]
struct AcpSessionState {
    text_segments: Vec<String>,
    tool_calls: Vec<AgentToolCallSummary>,
    tool_names: HashMap<String, String>,
    completed_tool_ids: std::collections::HashSet<String>,
    streamed_usage: Option<TokenUsage>,
    observed_model: Option<String>,
    cost_usd: Option<f64>,
    provider_meta: BTreeMap<String, Value>,
    vendor_by_model: BTreeMap<String, UsageEvidence>,
}

fn find_config_option<'a>(
    options: &'a [SessionConfigOption],
    target_category: &str,
    fallback_ids: &[&str],
) -> Option<&'a SessionConfigOption> {
    options
        .iter()
        .find(|opt| match opt.category.as_ref() {
            Some(SessionConfigOptionCategory::Model) => target_category == "model",
            Some(SessionConfigOptionCategory::ThoughtLevel) => target_category == "thought_level",
            Some(SessionConfigOptionCategory::Other(other)) => {
                other.eq_ignore_ascii_case(target_category)
            }
            _ => false,
        })
        .or_else(|| {
            options.iter().find(|opt| {
                let id_str = opt.id.0.as_ref();
                fallback_ids
                    .iter()
                    .any(|cand| id_str.eq_ignore_ascii_case(cand))
            })
        })
}

fn current_select_value(opt: &SessionConfigOption) -> Option<&str> {
    match &opt.kind {
        SessionConfigKind::Select(sel) => Some(sel.current_value.0.as_ref()),
        _ => None,
    }
}

/// Standards-based ACP v1 client driving `agent-client-protocol` over `Sandbox::spawn()`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AcpClient;

impl AcpClient {
    /// Execute a single ACP prompt turn inside `runtime.sandbox` using `launch`.
    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(
        name = "agent.acp.execute",
        skip(launch, request, runtime),
        fields(adapter = %launch.adapter_name, command = %launch.command)
    )]
    pub async fn execute(
        launch: &AcpLaunchConfig,
        request: &AgentRequest,
        runtime: AdapterRuntime,
    ) -> Result<AgentResponse, AgentError> {
        let started_at = Instant::now();
        let effective_model = request.model.as_deref().or(launch.default_model.as_deref());
        let effective_effort = request.effort.or(launch.default_effort);
        let effective_context_tier = request
            .provider_options
            .get("contextTier")
            .and_then(|v| {
                if v.is_null() {
                    Some(None)
                } else {
                    v.as_str()
                        .map(|s| (!s.trim().is_empty()).then(|| s.trim().to_owned()))
                }
            })
            .unwrap_or_else(|| launch.default_context_tier.clone());
        let structured_only = request.structured_usage_only || launch.structured_usage_only;

        let prepared = launch.to_prepared_launch(request, runtime.mcp_loopback_ports.clone());
        let network = NetworkPolicy::Online {
            allowed_loopback_ports: prepared.allowed_loopback_ports.clone(),
            allow_local_loopback: prepared.allow_local_loopback,
            listeners: Vec::new(),
        };

        let mut spawn_req = SpawnRequest::new(&prepared.command, &prepared.cwd);
        spawn_req.args = prepared.args.clone();
        spawn_req.network = network;
        spawn_req.writable_roots = prepared.writable_roots.clone();
        spawn_req.readable_roots = prepared.readable_roots.clone();
        spawn_req.env = prepared.env.clone();
        spawn_req.scratch_files = prepared.scratch_files.clone();
        spawn_req.timeout = prepared.timeout;

        let mut child = runtime.sandbox.spawn(spawn_req).await?;
        let progress = child.progress_handle();

        let stdin = child.take_stdin().ok_or_else(|| {
            AgentError::ProtocolError("confined child did not expose stdin pipe".to_owned())
        })?;
        let stdout = child.take_stdout().ok_or_else(|| {
            AgentError::ProtocolError("confined child did not expose stdout pipe".to_owned())
        })?;
        let stderr = child.take_stderr();

        // Spawn `child.wait()` immediately so `ThreeAxisTimeoutController` actively
        // enforces `total`, `inactivity`, and `progress` across the entire ACP session
        // (terminating the child and closing pipes to unblock `connect_with`).
        let mut wait_task = tokio::spawn(child.wait());
        let mut drop_guard = ChildDropCancelGuard::new(progress.clone());

        // Drain stderr concurrently so the child never blocks on stderr pipe pressure.
        let events_for_stderr = runtime.events.clone();
        let progress_for_stderr = progress.clone();
        let mut stderr_task = tokio::spawn(async move {
            let mut tail = BoundedTailBuffer::new(Some(STDERR_TAIL_BYTES));
            if let Some(mut pipe) = stderr {
                let mut buf = [0u8; 8192];
                while let Ok(n) = pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    progress_for_stderr.note_activity();
                    tail.push(&buf[..n]);
                    let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let _ = events_for_stderr.send(AgentEvent::Raw {
                        stream: RawStream::Stderr,
                        text: chunk,
                    });
                }
            }
            tail.into_string_lossy()
        });

        let state = Arc::new(Mutex::new(AcpSessionState::default()));
        let policy = request.tools.clone().unwrap_or_default();
        let cancel_rx_for_perm = runtime.cancel_rx.clone();
        let events_for_notif = runtime.events.clone();
        let progress_for_notif = progress.clone();
        let state_for_notif = Arc::clone(&state);

        let tracked_stdout = ActivityTrackingReader {
            inner: stdout,
            progress: progress.clone(),
        };
        let transport = ByteStreams::new(stdin.compat_write(), tracked_stdout.compat());

        let mut cancel_rx = runtime.cancel_rx.clone();
        let progress_for_run = progress.clone();
        let state_for_run = Arc::clone(&state);
        let events_for_run = runtime.events.clone();
        let request_cwd = request.cwd.clone();
        let request_add_dirs = request
            .filesystem
            .as_ref()
            .map(|fs| fs.add_dirs.clone())
            .unwrap_or_default();
        let request_mcp = convert_mcp_servers(&request.mcp_servers);
        let request_prompt = request.prompt.clone();
        let request_system_prompt = request.system_prompt.clone();
        let session_meta_base = launch.session_meta.clone();
        let system_prompt_delivery = launch.system_prompt_delivery.clone();
        let requested_model_owned = effective_model.map(str::to_owned);
        let requested_effort = effective_effort;
        let requested_context_tier = effective_context_tier;

        let protocol_result: Result<
            (Option<AcpPromptResponse>, bool),
            agent_client_protocol::Error,
        > = Client
            .v1()
            .name("cadre")
            .on_receive_notification(
                async move |notif: SessionNotification, _cx| {
                    handle_session_notification(
                        &notif,
                        &state_for_notif,
                        &events_for_notif,
                        &progress_for_notif,
                    );
                    Ok(())
                },
                on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    if cancel_rx_for_perm.borrow().is_some() {
                        responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Cancelled,
                        ))?;
                        return Ok(());
                    }
                    let allowed = evaluate_tool_permission(&policy, &req.tool_call);
                    let outcome = select_permission_outcome(&req, allowed);
                    responder.respond(RequestPermissionResponse::new(outcome))?;
                    Ok(())
                },
                on_receive_request!(),
            )
            .connect_with(transport, async move |cx| {
                // 1. Initialize handshake (cancellable)
                let init_req = InitializeRequest::new(ProtocolVersion::V1)
                    .client_info(Implementation::new("cadre", crate::VERSION))
                    .client_capabilities(ClientCapabilities::new());
                let Some(init_resp) = race_with_cancel(
                    cx.send_request(init_req).block_task(),
                    &mut cancel_rx,
                    &progress_for_run,
                )
                .await?
                else {
                    return Ok((None, true));
                };

                // 2. Build session/new params (cwd, additionalDirectories, mcpServers, systemPrompt/_meta)
                let mut meta = session_meta_base;
                let mut effective_prompt = request_prompt;
                let mut native_system_prompt: Option<SystemPrompt> = None;

                if let Some(sys) = request_system_prompt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match system_prompt_delivery {
                        SystemPromptDelivery::AntigravityMetaAppend => {
                            let agy_entry = meta
                                .entry("antigravity".to_owned())
                                .or_insert_with(|| Value::Object(Map::new()));
                            if let Some(agy_obj) = agy_entry.as_object_mut() {
                                let sp_entry = agy_obj
                                    .entry("systemPrompt".to_owned())
                                    .or_insert_with(|| Value::Object(Map::new()));
                                if let Some(sp_obj) = sp_entry.as_object_mut() {
                                    sp_obj
                                        .insert("append".to_owned(), Value::String(sys.to_owned()));
                                }
                            }
                        }
                        SystemPromptDelivery::AutoOrPrepend => {
                            if init_resp
                                .agent_capabilities
                                .session_capabilities
                                .system_prompt
                                .is_some()
                            {
                                native_system_prompt = Some(
                                    SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(
                                        sys,
                                    ))])
                                    .mode(SystemPromptMode::Append),
                                );
                            } else {
                                effective_prompt = format!("{sys}\n\n{effective_prompt}");
                            }
                        }
                        SystemPromptDelivery::PrependToPrompt => {
                            effective_prompt = format!("{sys}\n\n{effective_prompt}");
                        }
                    }
                }

                let mut new_sess_req = NewSessionRequest::new(request_cwd)
                    .additional_directories(request_add_dirs)
                    .mcp_servers(request_mcp)
                    .system_prompt(native_system_prompt);
                if !meta.is_empty() {
                    new_sess_req = new_sess_req.meta(meta);
                }

                let Some(session_resp) = race_with_cancel(
                    cx.send_request(new_sess_req).block_task(),
                    &mut cancel_rx,
                    &progress_for_run,
                )
                .await?
                else {
                    return Ok((None, true));
                };
                let session_id = session_resp.session_id.clone();

                {
                    let mut st = state_for_run
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.provider_meta.insert(
                        "sessionId".to_owned(),
                        Value::String(session_id.0.to_string()),
                    );
                }

                // 3. Dynamic session/set_config_option matched by standard category
                let mut active_options = session_resp.config_options.unwrap_or_default();

                if let Some(ref model_target) = requested_model_owned
                    && let Some(opt) = find_config_option(&active_options, "model", &["model"])
                    && current_select_value(opt) != Some(model_target.as_str())
                {
                    let config_id = opt.id.clone();
                    let set_req = SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        config_id.clone(),
                        SessionConfigOptionValue::value_id(model_target.clone()),
                    );
                    match race_with_cancel(
                        cx.send_request(set_req).block_task(),
                        &mut cancel_rx,
                        &progress_for_run,
                    )
                    .await
                    {
                        Ok(Some(updated)) => active_options = updated.config_options,
                        Ok(None) => return Ok((None, true)),
                        Err(err) => {
                            tracing::warn!(
                                config_id = %config_id.0,
                                value = %model_target,
                                error = %err,
                                "ACP session/set_config_option failed; continuing with server default"
                            );
                        }
                    }
                }

                if let Some(effort_target) = requested_effort
                    && let Some(opt) = find_config_option(
                        &active_options,
                        "thought_level",
                        &["thought_level", "reasoning_effort"],
                    )
                {
                    let effort_str = effort_target.as_str();
                    if current_select_value(opt) != Some(effort_str) {
                        let config_id = opt.id.clone();
                        let set_req = SetSessionConfigOptionRequest::new(
                            session_id.clone(),
                            config_id.clone(),
                            SessionConfigOptionValue::value_id(effort_str),
                        );
                        match race_with_cancel(
                            cx.send_request(set_req).block_task(),
                            &mut cancel_rx,
                            &progress_for_run,
                        )
                        .await
                        {
                            Ok(Some(updated)) => active_options = updated.config_options,
                            Ok(None) => return Ok((None, true)),
                            Err(err) => {
                                tracing::warn!(
                                    config_id = %config_id.0,
                                    value = %effort_str,
                                    error = %err,
                                    "ACP session/set_config_option failed; continuing with server default"
                                );
                            }
                        }
                    }
                }

                if let Some(ref tier_target) = requested_context_tier
                    && let Some(opt) = find_config_option(
                        &active_options,
                        "contextTier",
                        &["context_tier", "contextTier"],
                    )
                    && current_select_value(opt) != Some(tier_target.as_str())
                {
                    let config_id = opt.id.clone();
                    let set_req = SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        config_id.clone(),
                        SessionConfigOptionValue::value_id(tier_target.clone()),
                    );
                    match race_with_cancel(
                        cx.send_request(set_req).block_task(),
                        &mut cancel_rx,
                        &progress_for_run,
                    )
                    .await
                    {
                        Ok(Some(updated)) => active_options = updated.config_options,
                        Ok(None) => return Ok((None, true)),
                        Err(err) => {
                            tracing::warn!(
                                config_id = %config_id.0,
                                value = %tier_target,
                                error = %err,
                                "ACP session/set_config_option failed; continuing with server default"
                            );
                        }
                    }
                }

                // Record active model from configOptions if reported.
                if let Some(model_opt) = find_config_option(&active_options, "model", &["model"])
                    && let Some(cur) = current_select_value(model_opt)
                    && !cur.trim().is_empty()
                {
                    let mut st = state_for_run
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if st.observed_model.is_none() {
                        st.observed_model = Some(cur.to_owned());
                    }
                }

                // 4. Send session/prompt and race against cooperative cancellation
                if let Some(reason) = cancel_rx.borrow().clone() {
                    let _ = cx.send_notification(CancelNotification::new(session_id));
                    progress_for_run.cancel(Some(reason));
                    return Ok((None, true));
                }

                let prompt_req = AcpPromptRequest {
                    session_id: session_id.clone(),
                    prompt: vec![ContentBlock::Text(TextContent::new(effective_prompt))],
                    meta: None,
                };
                let prompt_fut = cx.send_request(prompt_req).block_task();
                tokio::pin!(prompt_fut);

                let mut was_cancelled = false;
                let prompt_resp = loop {
                    tokio::select! {
                        biased;
                        res = &mut prompt_fut => break Some(res?),
                        changed = cancel_rx.changed() => {
                            if changed.is_ok() {
                                let cancel_reason = cancel_rx.borrow().clone();
                                if let Some(reason) = cancel_reason {
                                    was_cancelled = true;
                                    let _ = cx.send_notification(CancelNotification::new(session_id.clone()));
                                    if let Ok(Ok(resp)) =
                                        tokio::time::timeout(CANCEL_GRACE, &mut prompt_fut).await
                                    {
                                        break Some(resp);
                                    }
                                    progress_for_run.cancel(Some(reason));
                                    break None;
                                }
                            } else {
                                break Some(prompt_fut.await?);
                            }
                        }
                    }
                };

                if let Some(ref resp) = prompt_resp {
                    let mut st = state_for_run
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let st_ref = &mut *st;
                    extract_vendor_meta_usage(
                        resp.meta.as_ref(),
                        &mut st_ref.observed_model,
                        &mut st_ref.cost_usd,
                        &mut st_ref.provider_meta,
                        &mut st_ref.vendor_by_model,
                    );
                    if let Some(ref raw_usage) = resp.usage {
                        let ev = read_counters(raw_usage, false);
                        let observed = st.observed_model.clone();
                        let resolved_model = observed
                            .as_deref()
                            .or(requested_model_owned.as_deref())
                            .unwrap_or("unknown")
                            .to_owned();
                        let mut by_model = st.vendor_by_model.clone();
                        if by_model.is_empty()
                            && let Some(ref m) = observed
                        {
                            by_model.insert(m.clone(), ev.clone());
                        }
                        if let Some(mut built) = build_token_usage(
                            &ev,
                            &by_model,
                            resolved_model,
                            observed,
                            !by_model.is_empty(),
                            false,
                        ) {
                            // Preserve explicit totalTokens if reported by ACP v1
                            if let Some(explicit_total) = raw_usage
                                .get("totalTokens")
                                .or_else(|| raw_usage.get("total_tokens"))
                                .and_then(Value::as_u64)
                            {
                                built.total = explicit_total;
                            }
                            built.cost_usd = st.cost_usd;
                            let _ = events_for_run.send(AgentEvent::Usage {
                                usage: built.clone(),
                            });
                            st.streamed_usage = Some(built);
                        }
                    }
                }

                Ok((prompt_resp, was_cancelled))
            })
            .await;

        // Dropping the connection above closes stdin, signaling EOF so the ACP agent exits cleanly.
        // Bound the post-EOF reap wait so a server that ignores stdin EOF is terminated cleanly
        // without misclassifying an already-completed turn (`EndTurn`) as `Cancelled`.
        let mut eof_reap_triggered_cancel = false;
        let exec_res =
            if let Ok(join_res) = tokio::time::timeout(EOF_SHUTDOWN_GRACE, &mut wait_task).await {
                join_res.map_err(|e| {
                    AgentError::ProtocolError(format!("ACP child wait task panicked: {e}"))
                })??
            } else {
                eof_reap_triggered_cancel =
                    progress.cancel(Some("ACP server did not exit after stdin EOF".to_owned()));
                wait_task.await.map_err(|e| {
                    AgentError::ProtocolError(format!("ACP child wait task panicked: {e}"))
                })??
            };
        drop_guard.disarm();

        let stderr_text = if let Ok(Ok(s)) =
            tokio::time::timeout(Duration::from_secs(1), &mut stderr_task).await
        {
            s
        } else {
            stderr_task.abort();
            String::new()
        };

        let st = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let text = st.text_segments.join("");
        let tool_calls = st.tool_calls.clone();
        let observed_model = st.observed_model.clone();
        let cost_usd = st.cost_usd;
        let mut provider_meta = st.provider_meta.clone();
        let mut usage = st.streamed_usage.clone();
        drop(st);

        let duration_ms = exec_res
            .duration_ms
            .max(u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX));

        let child_cancelled_by_caller = exec_res.cancelled && !eof_reap_triggered_cancel;
        let cancelled = child_cancelled_by_caller
            || runtime.cancel_rx.borrow().is_some()
            || matches!(protocol_result, Ok((_, true)))
            || matches!(
                protocol_result,
                Ok((
                    Some(AcpPromptResponse {
                        stop_reason: StopReason::Cancelled,
                        ..
                    }),
                    _
                ))
            );

        if let Ok((Some(ref resp), _)) = protocol_result {
            provider_meta.insert(
                "stopReason".to_owned(),
                serde_json::to_value(resp.stop_reason).unwrap_or(Value::Null),
            );
        }

        if usage.is_none() {
            usage = parse_plain_text_token_usage(
                &text,
                &stderr_text,
                observed_model.as_deref().or(effective_model),
                structured_only,
            );
        }

        if cancelled {
            let cancel_message = if eof_reap_triggered_cancel {
                runtime.cancel_rx.borrow().clone()
            } else {
                exec_res
                    .cancel_reason
                    .or_else(|| runtime.cancel_rx.borrow().clone())
            }
            .unwrap_or_else(|| "Agent invocation cancelled".to_owned());

            return Ok(AgentResponse {
                ok: false,
                status: AgentRunStatus::Cancelled,
                adapter: launch.adapter_name.clone(),
                model: observed_model,
                text,
                exit_code: Some(exec_res.exit_code),
                duration_ms,
                queue_delay_ms: None,
                timeout_axis: exec_res.timeout_axis,
                usage,
                cost_usd,
                tool_calls,
                error: Some(AgentErrorDetail {
                    message: cancel_message,
                    kind: AgentErrorKind::Unknown,
                    retry_after_ms: None,
                    code: Some("AGENT_CANCELLED".to_owned()),
                }),
                stderr: stderr_text,
                raw_stdout: None,
                provider_meta: (!provider_meta.is_empty()).then_some(provider_meta),
            });
        }

        if exec_res.timed_out {
            return Ok(AgentResponse {
                ok: false,
                status: AgentRunStatus::TimedOut,
                adapter: launch.adapter_name.clone(),
                model: observed_model,
                text,
                exit_code: Some(exec_res.exit_code),
                duration_ms,
                queue_delay_ms: None,
                timeout_axis: exec_res.timeout_axis,
                usage,
                cost_usd,
                tool_calls,
                error: Some(AgentErrorDetail {
                    message: format!(
                        "Agent invocation timed out ({})",
                        exec_res.timeout_axis.map_or("total", |a| match a {
                            cadre_sandbox::TimeoutAxis::Total => "total",
                            cadre_sandbox::TimeoutAxis::Inactivity => "inactivity",
                            cadre_sandbox::TimeoutAxis::Progress => "progress",
                        })
                    ),
                    kind: AgentErrorKind::Unknown,
                    retry_after_ms: None,
                    code: Some("AGENT_TIMEOUT".to_owned()),
                }),
                stderr: stderr_text,
                raw_stdout: None,
                provider_meta: (!provider_meta.is_empty()).then_some(provider_meta),
            });
        }

        match protocol_result {
            Ok((Some(resp), _)) => {
                let is_refusal = matches!(resp.stop_reason, StopReason::Refusal);
                let ok = !is_refusal;
                let error = if ok {
                    None
                } else {
                    Some(AgentErrorDetail {
                        message: "Agent refused to complete prompt".to_owned(),
                        kind: AgentErrorKind::Unknown,
                        retry_after_ms: None,
                        code: Some("AGENT_PROTOCOL_ERROR".to_owned()),
                    })
                };
                Ok(AgentResponse {
                    ok,
                    status: if ok {
                        AgentRunStatus::Completed
                    } else {
                        AgentRunStatus::Failed
                    },
                    adapter: launch.adapter_name.clone(),
                    model: observed_model,
                    text,
                    exit_code: Some(exec_res.exit_code),
                    duration_ms,
                    queue_delay_ms: None,
                    timeout_axis: None,
                    usage,
                    cost_usd,
                    tool_calls,
                    error,
                    stderr: stderr_text,
                    raw_stdout: None,
                    provider_meta: (!provider_meta.is_empty()).then_some(provider_meta),
                })
            }
            Ok((None, _)) => {
                let classified = classify_error_kind(&stderr_text, &[], "");
                let message = if stderr_text.trim().is_empty() {
                    format!(
                        "ACP session ended without prompt response (exit code {})",
                        exec_res.exit_code
                    )
                } else {
                    stderr_text.trim().to_owned()
                };
                Ok(AgentResponse {
                    ok: false,
                    status: AgentRunStatus::Failed,
                    adapter: launch.adapter_name.clone(),
                    model: observed_model,
                    text,
                    exit_code: Some(exec_res.exit_code),
                    duration_ms,
                    queue_delay_ms: None,
                    timeout_axis: None,
                    usage,
                    cost_usd,
                    tool_calls,
                    error: Some(AgentErrorDetail {
                        message,
                        kind: classified.kind,
                        retry_after_ms: classified.retry_after_ms,
                        code: Some(error_kind_to_code(classified.kind).to_owned()),
                    }),
                    stderr: stderr_text,
                    raw_stdout: None,
                    provider_meta: (!provider_meta.is_empty()).then_some(provider_meta),
                })
            }
            Err(rpc_err) => {
                let err_msg = rpc_err.to_string();
                let detail = TransientFailureDetail {
                    message: Some(err_msg.clone()),
                    data: rpc_err.data.as_ref().and_then(Value::as_object).cloned(),
                    ..Default::default()
                };
                let classified = classify_error_kind(&stderr_text, &[detail], &err_msg);
                let message = if !err_msg.is_empty() {
                    err_msg
                } else if !stderr_text.trim().is_empty() {
                    stderr_text.trim().to_owned()
                } else {
                    format!("ACP protocol error (exit code {})", exec_res.exit_code)
                };
                let _ = runtime.events.send(AgentEvent::Error {
                    message: message.clone(),
                    kind: Some(classified.kind),
                    retry_after_ms: classified.retry_after_ms,
                });
                Ok(AgentResponse {
                    ok: false,
                    status: AgentRunStatus::Failed,
                    adapter: launch.adapter_name.clone(),
                    model: observed_model,
                    text,
                    exit_code: Some(exec_res.exit_code),
                    duration_ms,
                    queue_delay_ms: None,
                    timeout_axis: None,
                    usage,
                    cost_usd,
                    tool_calls,
                    error: Some(AgentErrorDetail {
                        message,
                        kind: classified.kind,
                        retry_after_ms: classified.retry_after_ms,
                        code: Some(error_kind_to_code(classified.kind).to_owned()),
                    }),
                    stderr: stderr_text,
                    raw_stdout: None,
                    provider_meta: (!provider_meta.is_empty()).then_some(provider_meta),
                })
            }
        }
    }
}

fn error_kind_to_code(kind: AgentErrorKind) -> &'static str {
    match kind {
        AgentErrorKind::RateLimit => "AGENT_RATE_LIMITED",
        AgentErrorKind::Transport => "AGENT_TRANSPORT_ERROR",
        AgentErrorKind::Auth => "AGENT_AUTH_ERROR",
        AgentErrorKind::Cli => "AGENT_CLI_ERROR",
        AgentErrorKind::Unknown => "AGENT_PROTOCOL_ERROR",
    }
}

fn select_permission_outcome(
    req: &RequestPermissionRequest,
    allowed: bool,
) -> RequestPermissionOutcome {
    let preferred_kinds: &[PermissionOptionKind] = if allowed {
        &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ]
    } else {
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ]
    };

    for target_kind in preferred_kinds {
        if let Some(opt) = req.options.iter().find(|o| o.kind == *target_kind) {
            return RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                opt.option_id.clone(),
            ));
        }
    }

    RequestPermissionOutcome::Cancelled
}

#[allow(clippy::too_many_lines)]
fn handle_session_notification(
    notif: &SessionNotification,
    state: &Arc<Mutex<AcpSessionState>>,
    events: &crate::types::AgentEventSender,
    progress: &cadre_sandbox::ProgressHandle,
) {
    progress.note_activity();
    let mut st = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let st_ref = &mut *st;
    extract_vendor_meta_usage(
        notif.meta.as_ref(),
        &mut st_ref.observed_model,
        &mut st_ref.cost_usd,
        &mut st_ref.provider_meta,
        &mut st_ref.vendor_by_model,
    );

    match &notif.update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            if let Some(text) = content_block_text(&chunk.content)
                && !text.is_empty()
            {
                st.text_segments.push(text.to_owned());
                let ev = AgentEvent::Text {
                    text: text.to_owned(),
                    delta: Some(true),
                    message_id: None,
                };
                if ev.is_progress_event() {
                    progress.note_progress();
                }
                let _ = events.send(ev);
            }
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            if let Some(text) = content_block_text(&chunk.content)
                && !text.is_empty()
            {
                let ev = AgentEvent::Thinking {
                    text: text.to_owned(),
                };
                progress.note_progress();
                let _ = events.send(ev);
            }
        }
        SessionUpdate::ToolCall(tc) => {
            let call_id = tc.tool_call_id.0.to_string();
            let name = tc
                .name
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| tc.title.clone());
            st.tool_names.insert(call_id.clone(), name.clone());
            let start_ev = AgentEvent::ToolStart {
                call_id: Some(call_id.clone()),
                name: name.clone(),
                args: tc.raw_input.clone(),
            };
            progress.note_progress();
            let _ = events.send(start_ev);

            if matches!(
                tc.status,
                ToolCallStatus::Completed | ToolCallStatus::Failed
            ) && st.completed_tool_ids.insert(call_id.clone())
            {
                let ok = tc.status == ToolCallStatus::Completed;
                st.tool_calls.push(AgentToolCallSummary {
                    name: name.clone(),
                    ok,
                });
                let _ = events.send(AgentEvent::ToolEnd {
                    call_id: Some(call_id),
                    name,
                    ok,
                    error: (!ok)
                        .then(|| tc.raw_output.as_ref().map(Value::to_string))
                        .flatten(),
                });
            }
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let call_id = update.tool_call_id.0.to_string();
            if let Some(title) = update
                .fields
                .name
                .as_ref()
                .or(update.fields.title.as_ref())
                .filter(|s| !s.is_empty())
            {
                st.tool_names.insert(call_id.clone(), title.clone());
            }
            let name = st
                .tool_names
                .get(&call_id)
                .cloned()
                .unwrap_or_else(|| "tool".to_owned());

            if let Some(status) = update.fields.status
                && matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed)
                && st.completed_tool_ids.insert(call_id.clone())
            {
                let ok = status == ToolCallStatus::Completed;
                st.tool_calls.push(AgentToolCallSummary {
                    name: name.clone(),
                    ok,
                });
                progress.note_progress();
                let _ = events.send(AgentEvent::ToolEnd {
                    call_id: Some(call_id),
                    name,
                    ok,
                    error: (!ok)
                        .then(|| update.fields.raw_output.as_ref().map(Value::to_string))
                        .flatten(),
                });
            }
        }
        SessionUpdate::TokenUsage(tu) => {
            let model_name = tu
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(ref m) = model_name {
                st.observed_model = Some(m.clone());
            }
            let input = tu.usage.input_tokens.unwrap_or(0);
            let output = tu.usage.output_tokens.unwrap_or(0);
            let cache_read = tu.usage.cached_read_tokens.filter(|&v| v > 0);
            let cache_write = tu.usage.cached_write_tokens.filter(|&v| v > 0);
            let thought = tu.usage.thought_tokens.filter(|&v| v > 0);
            let resolved_model = model_name
                .clone()
                .or_else(|| st.observed_model.clone())
                .unwrap_or_else(|| "unknown".to_owned());
            let mut by_model = BTreeMap::new();
            if resolved_model != "unknown" {
                by_model.insert(
                    resolved_model.clone(),
                    ModelTokenCounts {
                        input,
                        output,
                        cache_read,
                        cache_write,
                        thought,
                    },
                );
            }
            let status = if tu.usage.input_tokens.is_some() && tu.usage.output_tokens.is_some() {
                UsageStatus::Complete
            } else {
                UsageStatus::Partial
            };
            let turn_usage = TokenUsage {
                input,
                fresh_input: Some(
                    input
                        .saturating_sub(cache_read.unwrap_or(0))
                        .saturating_sub(cache_write.unwrap_or(0)),
                ),
                output,
                cache_read,
                cache_write,
                thought,
                total: tu.usage.total_tokens,
                model: resolved_model,
                observed_model: model_name.or_else(|| st.observed_model.clone()),
                by_model: (!by_model.is_empty()).then_some(by_model),
                cost_usd: None,
                status: Some(status),
                structured_only: true,
            };
            let merged = accumulate_turn_usage(st.streamed_usage.take(), turn_usage);
            let _ = events.send(AgentEvent::Usage {
                usage: merged.clone(),
            });
            st.streamed_usage = Some(merged);
        }
        SessionUpdate::UsageUpdate(uu) => {
            if let Some(ref cost) = uu.cost
                && cost.amount.is_finite()
                && cost.amount >= 0.0
            {
                st.cost_usd = Some(cost.amount);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::ToolCallUpdateFields;

    fn tool_update(title: &str, kind: Option<ToolKind>) -> ToolCallUpdate {
        let mut fields = ToolCallUpdateFields::new().title(title.to_owned());
        if let Some(k) = kind {
            fields = fields.kind(k);
        }
        ToolCallUpdate::new("tc-1", fields)
    }

    #[test]
    fn tool_policy_enforces_shell_write_delegate_and_lists() {
        let shell_tc = tool_update("Run cargo test", Some(ToolKind::Execute));
        let write_tc = tool_update("Edit Cargo.toml", Some(ToolKind::Edit));
        let read_tc = tool_update("Read Cargo.toml", Some(ToolKind::Read));
        let delegate_tc = tool_update("invoke_subagent", Some(ToolKind::Other));

        let default_policy = ToolPolicy::default();
        assert!(evaluate_tool_permission(&default_policy, &shell_tc));
        assert!(evaluate_tool_permission(&default_policy, &write_tc));
        assert!(evaluate_tool_permission(&default_policy, &read_tc));
        assert!(evaluate_tool_permission(&default_policy, &delegate_tc));

        let readonly_policy = ToolPolicy {
            shell: Some(false),
            write: Some(false),
            delegate: Some(false),
            ..Default::default()
        };
        assert!(!evaluate_tool_permission(&readonly_policy, &shell_tc));
        assert!(!evaluate_tool_permission(&readonly_policy, &write_tc));
        assert!(evaluate_tool_permission(&readonly_policy, &read_tc));
        assert!(!evaluate_tool_permission(&readonly_policy, &delegate_tc));

        let allowlist_policy = ToolPolicy {
            allow: Some(vec!["read".into()]),
            ..Default::default()
        };
        assert!(evaluate_tool_permission(&allowlist_policy, &read_tc));
        assert!(!evaluate_tool_permission(&allowlist_policy, &shell_tc));

        let denylist_policy = ToolPolicy {
            deny: Some(vec!["Read*".into()]),
            ..Default::default()
        };
        assert!(!evaluate_tool_permission(&denylist_policy, &read_tc));
    }

    #[test]
    fn empty_allowlist_fails_closed_for_all_tool_categories() {
        let shell_tc = tool_update("Run cargo test", Some(ToolKind::Execute));
        let write_tc = tool_update("Edit Cargo.toml", Some(ToolKind::Edit));
        let read_tc = tool_update("Read Cargo.toml", Some(ToolKind::Read));
        let delegate_tc = tool_update("invoke_subagent", Some(ToolKind::Other));

        let empty_allow_policy = ToolPolicy {
            allow: Some(vec![]),
            ..Default::default()
        };
        assert!(!evaluate_tool_permission(&empty_allow_policy, &read_tc));
        assert!(!evaluate_tool_permission(&empty_allow_policy, &write_tc));
        assert!(!evaluate_tool_permission(&empty_allow_policy, &shell_tc));
        assert!(!evaluate_tool_permission(&empty_allow_policy, &delegate_tc));
    }
}
