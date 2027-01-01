use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cadre_sandbox::{
    ChildStderr, ChildStdin, ChildStdout, ConfinedChild, Sandbox, SpawnRequest, ThreeAxisTimeout,
    TimeoutAxis,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::error::{AgentError, AgentErrorKind, Result};
use crate::log_sink::FileLogSink;
use crate::tool_policy::{PermissionOption, select_permission_option};
use crate::transient::{classify_process_error, classify_rpc_error};
use crate::types::{
    AcpLaunchConfig, AgentEvent, AgentResponse, AgentRunRequest, McpServerSpec, TokenUsage,
    ToolCallSummary,
};

const MAX_RPC_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 256 * 1024;
const ACP_PROTOCOL_VERSION: u64 = 1;

/// Executes a full generic ACP session (`initialize` -> `session/new` -> `session/prompt`)
/// inside a confined `cadre-sandbox` child process.
pub(crate) async fn run_acp_session(
    request: &AgentRunRequest,
    cancel: CancellationToken,
    event_tx: Option<mpsc::Sender<AgentEvent>>,
    log_sink: Option<&FileLogSink>,
) -> Result<AgentResponse> {
    validate_request(request)?;

    let started_at = Instant::now();
    let launch = &request.acp_launch;

    let sandbox = build_agent_sandbox(request)?;
    let spawn_req = SpawnRequest {
        command: launch.command.clone(),
        args: launch.args.clone(),
        cwd: Some(launch.cwd.clone()),
        env: launch.env.clone(),
        network: Some(launch.network),
        timeouts: Some(launch.timeout),
        scratch_files: Vec::new(),
        pipe_stdin: true,
    };

    // Keep child cancellation independent so we can send cooperative `session/cancel`
    // before force-killing the confined process tree.
    let child_cancel = CancellationToken::new();
    let mut child = sandbox.spawn_with_cancel(spawn_req, child_cancel)?;
    let timeout = child.timeout_tracker();

    let stdin = child
        .take_stdin()
        .ok_or_else(|| AgentError::transport("confined ACP child missing stdin pipe"))?;
    let stdout = child
        .take_stdout()
        .ok_or_else(|| AgentError::transport("confined ACP child missing stdout pipe"))?;
    let stderr = child.take_stderr();

    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_task = stderr
        .map(|stream| spawn_stderr_drain(stream, Arc::clone(&stderr_buf), Arc::clone(&timeout)));

    let mut session = AcpSession {
        stdin: Some(stdin),
        stdout: BufReader::new(stdout),
        launch,
        invocation_id: request.invocation_id.as_deref(),
        event_tx,
        log_sink,
        timeout: Arc::clone(&timeout),
        cancel: cancel.clone(),
        next_id: 1,
        session_id: None,
        state: SessionState::new(launch.model.clone()),
    };

    let outcome = session.execute(&request.prompt).await;
    // Close stdin so well-behaved ACP agents observe EOF and exit cleanly.
    session.stdin.take();

    Ok(finalize_session_outcome(
        session,
        outcome,
        child,
        stderr_task,
        &stderr_buf,
        started_at,
    )
    .await)
}

async fn finalize_session_outcome(
    session: AcpSession<'_>,
    outcome: SessionOutcome,
    mut child: ConfinedChild,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    stderr_buf: &Arc<Mutex<Vec<u8>>>,
    started_at: Instant,
) -> AgentResponse {
    let kill_grace_ms = session.launch.timeout.kill_grace_ms;
    let post_exit_drain = Duration::from_millis(session.launch.timeout.post_exit_drain_ms);

    let graceful = matches!(
        outcome,
        SessionOutcome::Completed { .. }
            | SessionOutcome::RpcError { .. }
            | SessionOutcome::UnexpectedEof { .. }
            | SessionOutcome::Cancelled { cooperative: true }
    );

    let exit_code = if graceful {
        finish_child_gracefully(child, kill_grace_ms).await
    } else {
        let _ = child.kill().await;
        drop(child);
        None
    };
    let stderr_text = finish_stderr_drain(stderr_task, stderr_buf, post_exit_drain).await;

    let (kind, message, retry_after_ms, timed_out, cancelled) = match outcome {
        SessionOutcome::Completed { stop_reason } => {
            return AgentResponse {
                ok: true,
                text: session.state.text,
                stop_reason,
                model: session.state.model,
                usage: session.state.usage,
                tool_calls: session.state.tool_calls,
                duration_ms: elapsed_ms(started_at),
                error_kind: None,
                error_message: None,
                retry_after_ms: None,
                timed_out: None,
                cancelled: false,
                exit_code,
                stderr: stderr_text,
            };
        }
        SessionOutcome::RpcError {
            code,
            message,
            data,
        } => {
            let c = classify_rpc_error(code, &message, data.as_ref(), &stderr_text);
            (c.kind, c.message, c.retry_after_ms, None, false)
        }
        SessionOutcome::UnexpectedEof { context } => {
            let c = classify_process_error(exit_code, &context, &stderr_text);
            (c.kind, c.message, c.retry_after_ms, None, false)
        }
        SessionOutcome::ProtocolError { message } => {
            (AgentErrorKind::Protocol, message, None, None, false)
        }
        SessionOutcome::TimedOut { axis } => (
            AgentErrorKind::Timeout,
            format!("ACP agent exceeded {axis:?} timeout"),
            None,
            Some(axis),
            false,
        ),
        SessionOutcome::Cancelled { .. } => (
            AgentErrorKind::Cancelled,
            "ACP agent invocation was cancelled".to_string(),
            None,
            None,
            true,
        ),
    };

    session
        .finish_error(
            started_at,
            kind,
            message,
            retry_after_ms,
            timed_out,
            cancelled,
            exit_code,
            stderr_text,
        )
        .await
}

fn validate_request(request: &AgentRunRequest) -> Result<()> {
    if request.acp_launch.command.trim().is_empty() {
        return Err(AgentError::invalid_config(
            "acpLaunch.command must be non-empty",
        ));
    }
    if request.acp_launch.cwd.as_os_str().is_empty() {
        return Err(AgentError::invalid_config(
            "acpLaunch.cwd must be non-empty",
        ));
    }
    Ok(())
}

fn build_agent_sandbox(request: &AgentRunRequest) -> Result<Sandbox> {
    let mut cfg = request.sandbox.clone();
    cfg.fs_policy
        .read_roots
        .extend(request.acp_launch.extra_read_roots.iter().cloned());
    cfg.fs_policy
        .write_roots
        .extend(request.acp_launch.extra_write_roots.iter().cloned());
    cfg.fs_policy
        .deny_write_roots
        .extend(request.acp_launch.deny_write_roots.iter().cloned());
    Ok(Sandbox::new(cfg)?)
}

enum SessionOutcome {
    Completed {
        stop_reason: Option<String>,
    },
    RpcError {
        code: Option<i64>,
        message: String,
        data: Option<Value>,
    },
    UnexpectedEof {
        context: String,
    },
    ProtocolError {
        message: String,
    },
    TimedOut {
        axis: TimeoutAxis,
    },
    Cancelled {
        cooperative: bool,
    },
}

struct SessionState {
    text: String,
    model: Option<String>,
    usage: TokenUsage,
    tool_calls: Vec<ToolCallSummary>,
    tool_call_index: HashMap<String, usize>,
    synthetic_call_seq: u64,
}

impl SessionState {
    fn new(model: Option<String>) -> Self {
        Self {
            text: String::new(),
            model,
            usage: TokenUsage::default(),
            tool_calls: Vec::new(),
            tool_call_index: HashMap::new(),
            synthetic_call_seq: 0,
        }
    }

    fn record_tool_start(
        &mut self,
        call_id: String,
        tool_name: String,
        kind: Option<String>,
        input: Option<Value>,
    ) {
        if let Some(&idx) = self.tool_call_index.get(&call_id) {
            let entry = &mut self.tool_calls[idx];
            if !tool_name.is_empty() {
                entry.tool_name = tool_name;
            }
            if kind.is_some() {
                entry.kind = kind;
            }
            if input.is_some() {
                entry.input = input;
            }
            return;
        }
        let idx = self.tool_calls.len();
        self.tool_call_index.insert(call_id.clone(), idx);
        self.tool_calls.push(ToolCallSummary {
            call_id,
            tool_name,
            kind,
            status: "running".to_string(),
            input,
            output: None,
        });
    }

    fn record_tool_update(
        &mut self,
        call_id: &str,
        tool_name: Option<String>,
        kind: Option<String>,
        status: Option<String>,
        output: Option<Value>,
    ) -> (String, String) {
        if let Some(&idx) = self.tool_call_index.get(call_id) {
            let entry = &mut self.tool_calls[idx];
            if let Some(name) = tool_name
                && !name.is_empty()
            {
                entry.tool_name = name;
            }
            if kind.is_some() {
                entry.kind = kind;
            }
            if let Some(st) = status {
                entry.status = st;
            }
            if output.is_some() {
                entry.output = output;
            }
            return (entry.tool_name.clone(), entry.status.clone());
        }

        let resolved_name = tool_name.unwrap_or_else(|| "tool".to_string());
        let resolved_status = status.unwrap_or_else(|| "running".to_string());
        let idx = self.tool_calls.len();
        self.tool_call_index.insert(call_id.to_string(), idx);
        self.tool_calls.push(ToolCallSummary {
            call_id: call_id.to_string(),
            tool_name: resolved_name.clone(),
            kind,
            status: resolved_status.clone(),
            input: None,
            output,
        });
        (resolved_name, resolved_status)
    }
}

struct AcpSession<'a> {
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    launch: &'a AcpLaunchConfig,
    invocation_id: Option<&'a str>,
    event_tx: Option<mpsc::Sender<AgentEvent>>,
    log_sink: Option<&'a FileLogSink>,
    timeout: Arc<ThreeAxisTimeout>,
    cancel: CancellationToken,
    next_id: u64,
    session_id: Option<String>,
    state: SessionState,
}

impl AcpSession<'_> {
    async fn execute(&mut self, prompt: &str) -> SessionOutcome {
        // 1. initialize
        let init_params = json!({
            "protocolVersion": ACP_PROTOCOL_VERSION,
            "clientCapabilities": {
                "fs": {
                    "readTextFile": false,
                    "writeTextFile": false,
                },
                "terminal": false,
            },
            "clientInfo": {
                "name": "cadre-agent",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let _init_res = match self.call_rpc("initialize", init_params).await {
            RpcStep::Result(v) => v,
            RpcStep::Outcome(outcome) => return outcome,
        };

        // 2. session/new
        let session_params = build_session_new_params(self.launch);
        let session_res = match self.call_rpc("session/new", session_params).await {
            RpcStep::Result(v) => v,
            RpcStep::Outcome(outcome) => return outcome,
        };

        let Some(session_id) = session_res
            .get("sessionId")
            .or_else(|| session_res.get("session_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
        else {
            return SessionOutcome::ProtocolError {
                message: "ACP session/new response missing sessionId".to_string(),
            };
        };
        if self.state.model.is_none() {
            self.state.model = extract_model_from_value(&session_res);
        }
        self.session_id = Some(session_id.clone());

        // 3. session/prompt
        let prompt_params = json!({
            "sessionId": session_id,
            "prompt": [{
                "type": "text",
                "text": prompt,
            }],
        });
        let prompt_res = match self.call_rpc("session/prompt", prompt_params).await {
            RpcStep::Result(v) => v,
            RpcStep::Outcome(outcome) => return outcome,
        };

        if let Some(model) = extract_model_from_value(&prompt_res) {
            self.state.model = Some(model);
        }
        if let Some(usage_val) = prompt_res
            .get("usage")
            .or_else(|| prompt_res.get("_meta").and_then(|m| m.get("usage")))
            && let Some(usage) = TokenUsage::from_acp_value(usage_val, self.state.model.as_deref())
        {
            self.state.usage.merge(&usage);
            self.timeout.note_progress();
            self.emit(AgentEvent::Usage { usage }).await;
        }

        let stop_reason = prompt_res
            .get("stopReason")
            .or_else(|| prompt_res.get("stop_reason"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        SessionOutcome::Completed { stop_reason }
    }

    async fn call_rpc(&mut self, method: &str, params: Value) -> RpcStep {
        let req_id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        });
        if let Err(msg) = self.write_json(&payload).await {
            return RpcStep::Outcome(SessionOutcome::UnexpectedEof {
                context: format!("failed sending ACP {method} request: {msg}"),
            });
        }

        loop {
            let line = tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    let cooperative = self.perform_cooperative_cancel(req_id).await;
                    return RpcStep::Outcome(SessionOutcome::Cancelled { cooperative });
                }
                axis = self.timeout.wait_expired() => {
                    return RpcStep::Outcome(SessionOutcome::TimedOut { axis });
                }
                read_res = read_bounded_line(&mut self.stdout, MAX_RPC_LINE_BYTES) => {
                    match read_res {
                        Ok(Some(line)) => {
                            self.timeout.note_activity();
                            line
                        }
                        Ok(None) => {
                            return RpcStep::Outcome(SessionOutcome::UnexpectedEof {
                                context: format!("ACP agent exited before responding to {method}"),
                            });
                        }
                        Err(err) => {
                            return RpcStep::Outcome(SessionOutcome::UnexpectedEof {
                                context: format!("error reading ACP stdout during {method}: {err}"),
                            });
                        }
                    }
                }
            };

            if let Some(step) = self.handle_incoming_line(&line, req_id, false).await {
                return step;
            }
        }
    }

    async fn perform_cooperative_cancel(&mut self, pending_req_id: u64) -> bool {
        let Some(session_id) = self.session_id.clone() else {
            return false;
        };

        let cancel_msg = json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": session_id,
            },
        });
        if self.write_json(&cancel_msg).await.is_err() {
            return false;
        }

        let grace_ms = self.launch.timeout.kill_grace_ms.clamp(50, 1_500);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(grace_ms);

        loop {
            match tokio::time::timeout_at(
                deadline,
                read_bounded_line(&mut self.stdout, MAX_RPC_LINE_BYTES),
            )
            .await
            {
                Ok(Ok(Some(line))) => {
                    if self
                        .handle_incoming_line(&line, pending_req_id, true)
                        .await
                        .is_some()
                    {
                        return true;
                    }
                }
                Ok(Ok(None)) => return true,
                Ok(Err(_)) | Err(_) => return false,
            }
        }
    }

    async fn handle_incoming_line(
        &mut self,
        raw_line: &str,
        expected_id: u64,
        cancelling: bool,
    ) -> Option<RpcStep> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return None;
        }

        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                debug!(error = %err, line = trimmed, "ignoring non-JSON line on ACP stdout");
                self.emit(AgentEvent::Raw {
                    method: "stdout/non_json".to_string(),
                    params: json!({ "line": trimmed }),
                })
                .await;
                return None;
            }
        };

        let obj = value.as_object()?;

        // Incoming request or notification from the agent (`method` present).
        if let Some(method) = obj.get("method").and_then(Value::as_str) {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if let Some(req_id) = obj.get("id").cloned()
                && !req_id.is_null()
            {
                self.handle_agent_request(req_id, method, params, cancelling)
                    .await;
            } else {
                self.handle_agent_notification(method, params).await;
            }
            return None;
        }

        // Response to a client->agent RPC request (`id` present, no `method`).
        if let Some(resp_id) = obj.get("id").and_then(Value::as_u64) {
            if resp_id != expected_id {
                debug!(
                    expected = expected_id,
                    received = resp_id,
                    "ignoring mismatched JSON-RPC response id"
                );
                return None;
            }
            if let Some(err_obj) = obj.get("error").and_then(Value::as_object) {
                let code = err_obj.get("code").and_then(Value::as_i64);
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("ACP JSON-RPC error")
                    .to_string();
                let data = err_obj.get("data").cloned();
                return Some(RpcStep::Outcome(SessionOutcome::RpcError {
                    code,
                    message,
                    data,
                }));
            }
            return Some(RpcStep::Result(
                obj.get("result").cloned().unwrap_or(Value::Null),
            ));
        }

        None
    }

    async fn handle_agent_request(
        &mut self,
        req_id: Value,
        method: &str,
        params: Value,
        cancelling: bool,
    ) {
        if method == "session/request_permission" {
            let response = self
                .evaluate_permission_request(req_id, &params, cancelling)
                .await;
            if let Err(err) = self.write_json(&response).await {
                warn!(error = %err, "failed to send ACP permission response");
            }
            return;
        }

        // Deterministically reject unsupported host-side RPC methods (e.g. `fs/*`, `terminal/*`)
        // so the agent never hangs waiting for a host callback.
        let error_resp = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": format!("unsupported host RPC method: {method}"),
            },
        });
        if let Err(err) = self.write_json(&error_resp).await {
            warn!(method, error = %err, "failed to send method-not-found RPC error");
        }
    }

    async fn evaluate_permission_request(
        &mut self,
        req_id: Value,
        params: &Value,
        cancelling: bool,
    ) -> Value {
        let tool_call = params.get("toolCall").unwrap_or(params);
        let tool_name = tool_call
            .get("toolName")
            .or_else(|| tool_call.get("name"))
            .or_else(|| tool_call.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let kind = tool_call
            .get("kind")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let options = parse_permission_options(params);

        if cancelling {
            self.emit(AgentEvent::PermissionDecision {
                tool_name,
                kind,
                allowed: false,
                reason: "cancelled while session cancellation in progress".to_string(),
            })
            .await;
            return json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "outcome": { "outcome": "cancelled" } },
            });
        }

        let decision = self
            .launch
            .tool_policy
            .evaluate(&tool_name, kind.as_deref());

        self.emit(AgentEvent::PermissionDecision {
            tool_name,
            kind,
            allowed: decision.allowed,
            reason: decision.reason,
        })
        .await;

        let outcome = select_permission_option(&options, decision.allowed).map_or_else(
            || json!({ "outcome": "cancelled" }),
            |option_id| {
                json!({
                    "outcome": "selected",
                    "optionId": option_id,
                })
            },
        );

        json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "outcome": outcome },
        })
    }

    async fn handle_agent_notification(&mut self, method: &str, params: Value) {
        if method != "session/update" {
            self.emit(AgentEvent::Raw {
                method: method.to_string(),
                params,
            })
            .await;
            return;
        }

        let update = params.get("update").unwrap_or(&params);
        let kind = update
            .get("sessionUpdate")
            .or_else(|| update.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");

        match kind {
            "agent_message_chunk" => {
                if let Some(text) = extract_chunk_text(update) {
                    self.state.text.push_str(&text);
                    self.emit(AgentEvent::AssistantText { text }).await;
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = extract_chunk_text(update) {
                    self.emit(AgentEvent::Thinking { text }).await;
                }
            }
            "tool_call" => self.handle_tool_call_start(update).await,
            "tool_call_update" => self.handle_tool_call_update(update).await,
            "usage_update" | "usage" => {
                let usage_val = update.get("usage").unwrap_or(update);
                if let Some(usage) =
                    TokenUsage::from_acp_value(usage_val, self.state.model.as_deref())
                {
                    self.state.usage.merge(&usage);
                    self.emit(AgentEvent::Usage { usage }).await;
                }
            }
            _ => {
                if let Some(usage_val) = update
                    .get("usage")
                    .or_else(|| update.get("_meta").and_then(|m| m.get("usage")))
                    && let Some(usage) =
                        TokenUsage::from_acp_value(usage_val, self.state.model.as_deref())
                {
                    self.state.usage.merge(&usage);
                    self.emit(AgentEvent::Usage { usage }).await;
                } else {
                    self.emit(AgentEvent::Raw {
                        method: method.to_string(),
                        params,
                    })
                    .await;
                }
            }
        }
    }

    async fn handle_tool_call_start(&mut self, update: &Value) {
        let call_id = extract_call_id(update, &mut self.state.synthetic_call_seq);
        let tool_name = update
            .get("toolName")
            .or_else(|| update.get("name"))
            .or_else(|| update.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let tool_kind = update
            .get("kind")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let input = update
            .get("rawInput")
            .or_else(|| update.get("input"))
            .cloned();

        self.state.record_tool_start(
            call_id.clone(),
            tool_name.clone(),
            tool_kind.clone(),
            input.clone(),
        );
        self.emit(AgentEvent::ToolStart {
            call_id,
            tool_name,
            kind: tool_kind,
            input,
        })
        .await;
    }

    async fn handle_tool_call_update(&mut self, update: &Value) {
        let call_id = extract_call_id(update, &mut self.state.synthetic_call_seq);
        let tool_name = update
            .get("toolName")
            .or_else(|| update.get("name"))
            .or_else(|| update.get("title"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let tool_kind = update
            .get("kind")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let status = update
            .get("status")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let output = update
            .get("rawOutput")
            .or_else(|| update.get("output"))
            .or_else(|| update.get("content"))
            .cloned();

        let (resolved_name, resolved_status) =
            self.state
                .record_tool_update(&call_id, tool_name, tool_kind, status, output.clone());

        if is_terminal_tool_status(&resolved_status) {
            self.emit(AgentEvent::ToolEnd {
                call_id,
                tool_name: resolved_name,
                status: resolved_status,
                output,
            })
            .await;
        } else {
            self.timeout.note_progress();
        }
    }

    async fn write_json(&mut self, value: &Value) -> std::result::Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("stdin already closed".to_string());
        };
        let mut encoded = serde_json::to_string(value).map_err(|e| e.to_string())?;
        encoded.push('\n');
        stdin
            .write_all(encoded.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())
    }

    async fn emit(&self, event: AgentEvent) {
        if event.is_progress() {
            self.timeout.note_progress();
        }
        if let Some(sink) = self.log_sink
            && let Err(err) = sink.write_event(self.invocation_id, &event).await
        {
            warn!(error = %err, "failed to write agent event to JSONL log sink");
        }
        if let Some(tx) = self.event_tx.as_ref() {
            let _ = tx.send(event).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_error(
        self,
        started_at: Instant,
        kind: AgentErrorKind,
        message: String,
        retry_after_ms: Option<u64>,
        timed_out: Option<TimeoutAxis>,
        cancelled: bool,
        exit_code: Option<i32>,
        stderr: String,
    ) -> AgentResponse {
        self.emit(AgentEvent::Error {
            kind,
            message: message.clone(),
            retry_after_ms,
        })
        .await;
        AgentResponse {
            ok: false,
            text: self.state.text,
            stop_reason: None,
            model: self.state.model,
            usage: self.state.usage,
            tool_calls: self.state.tool_calls,
            duration_ms: elapsed_ms(started_at),
            error_kind: Some(kind),
            error_message: Some(message),
            retry_after_ms,
            timed_out,
            cancelled,
            exit_code,
            stderr,
        }
    }
}

enum RpcStep {
    Result(Value),
    Outcome(SessionOutcome),
}

pub(crate) fn build_session_new_params(launch: &AcpLaunchConfig) -> Value {
    let mcp_servers: Vec<Value> = launch
        .mcp_servers
        .iter()
        .map(mcp_server_to_acp_value)
        .collect();

    let mut meta: Map<String, Value> = launch
        .session_meta
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if let Some(model) = &launch.model {
        meta.insert("model".to_string(), Value::String(model.clone()));
    }
    if let Some(effort) = &launch.effort {
        meta.insert("effort".to_string(), Value::String(effort.clone()));
    }
    if let Some(system_prompt) = &launch.system_prompt {
        meta.insert(
            "systemPrompt".to_string(),
            Value::String(system_prompt.clone()),
        );
    }

    let mut params = Map::new();
    params.insert(
        "cwd".to_string(),
        Value::String(launch.cwd.to_string_lossy().into_owned()),
    );
    params.insert("mcpServers".to_string(), Value::Array(mcp_servers));
    if !meta.is_empty() {
        params.insert("_meta".to_string(), Value::Object(meta));
    }
    Value::Object(params)
}

fn mcp_server_to_acp_value(spec: &McpServerSpec) -> Value {
    match spec {
        McpServerSpec::Stdio {
            name,
            command,
            args,
            env,
            cwd,
        } => {
            let env_arr: Vec<Value> = env
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": v }))
                .collect();
            let mut obj = Map::new();
            obj.insert("name".to_string(), Value::String(name.clone()));
            obj.insert("command".to_string(), Value::String(command.clone()));
            obj.insert("args".to_string(), json!(args));
            obj.insert("env".to_string(), Value::Array(env_arr));
            if let Some(dir) = cwd {
                obj.insert(
                    "cwd".to_string(),
                    Value::String(dir.to_string_lossy().into_owned()),
                );
            }
            Value::Object(obj)
        }
        McpServerSpec::Http { name, url, headers } => {
            let header_arr: Vec<Value> = headers
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": v }))
                .collect();
            json!({
                "type": "http",
                "name": name,
                "url": url,
                "headers": header_arr,
            })
        }
    }
}

fn parse_permission_options(params: &Value) -> Vec<PermissionOption> {
    params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let option_id = item
                        .get("optionId")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)?
                        .to_string();
                    let kind = item
                        .get("kind")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    Some(PermissionOption {
                        option_id,
                        kind,
                        name,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn extract_chunk_text(update: &Value) -> Option<String> {
    if let Some(text) = update
        .get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
    {
        return Some(text.to_string());
    }
    if let Some(text) = update.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(content) = update.get("content").and_then(Value::as_str) {
        return Some(content.to_string());
    }
    None
}

fn extract_call_id(update: &Value, seq: &mut u64) -> String {
    if let Some(id) = update
        .get("toolCallId")
        .or_else(|| update.get("callId"))
        .or_else(|| update.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return id.to_string();
    }
    *seq = seq.saturating_add(1);
    format!("call_{}", *seq)
}

fn extract_model_from_value(v: &Value) -> Option<String> {
    v.get("model")
        .or_else(|| v.get("modelId"))
        .or_else(|| v.get("models").and_then(|m| m.get("currentModelId")))
        .or_else(|| v.get("_meta").and_then(|m| m.get("model")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn is_terminal_tool_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "failed" | "error" | "cancelled" | "canceled" | "denied" | "rejected"
    )
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }

        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            let remaining = max_bytes.saturating_sub(buf.len());
            buf.extend_from_slice(&available[..take.min(remaining)]);
            reader.consume(take);
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }

        let avail_len = available.len();
        if buf.len() + avail_len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("ACP JSON-RPC line exceeded maximum size of {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(avail_len);
    }
}

fn spawn_stderr_drain(
    mut stream: ChildStderr,
    buf: Arc<Mutex<Vec<u8>>>,
    timeout: Arc<ThreeAxisTimeout>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    timeout.note_activity();
                    let mut guard = match buf.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if guard.len() < MAX_STDERR_BYTES {
                        let take = n.min(MAX_STDERR_BYTES - guard.len());
                        guard.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
    })
}

async fn finish_stderr_drain(
    task: Option<tokio::task::JoinHandle<()>>,
    buf: &Arc<Mutex<Vec<u8>>>,
    drain_limit: Duration,
) -> String {
    if let Some(handle) = task {
        let abort_handle = handle.abort_handle();
        if tokio::time::timeout(drain_limit, handle).await.is_err() {
            abort_handle.abort();
        }
    }
    let bytes = match buf.lock() {
        Ok(mut g) => std::mem::take(&mut *g),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn finish_child_gracefully(child: ConfinedChild, kill_grace_ms: u64) -> Option<i32> {
    let exit_grace = Duration::from_millis(kill_grace_ms.clamp(50, 500));
    match tokio::time::timeout(exit_grace, child.wait()).await {
        Ok(Ok(status)) => status.exit_code,
        Ok(Err(_)) | Err(_) => None,
    }
}

fn elapsed_ms(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn builds_session_new_params_with_merged_meta_and_mcp_servers() {
        let mut launch = AcpLaunchConfig::new("agent", "/repo")
            .with_model("override-model")
            .with_effort("high")
            .with_system_prompt("Be concise.");
        launch
            .session_meta
            .insert("model".to_string(), json!("default-model"));
        launch
            .session_meta
            .insert("customFlag".to_string(), json!(true));
        launch.mcp_servers.push(McpServerSpec::Stdio {
            name: "local".to_string(),
            command: "mcp-bin".to_string(),
            args: vec!["--serve".to_string()],
            env: BTreeMap::from([("TOKEN".to_string(), "xyz".to_string())]),
            cwd: Some(PathBuf::from("/repo")),
        });
        launch.mcp_servers.push(McpServerSpec::Http {
            name: "remote".to_string(),
            url: "https://mcp.example/sse".to_string(),
            headers: BTreeMap::from([("X-Key".to_string(), "k".to_string())]),
        });

        let params = build_session_new_params(&launch);
        assert_eq!(params["cwd"], "/repo");
        assert_eq!(params["_meta"]["model"], "override-model");
        assert_eq!(params["_meta"]["effort"], "high");
        assert_eq!(params["_meta"]["systemPrompt"], "Be concise.");
        assert_eq!(params["_meta"]["customFlag"], true);

        let servers = params["mcpServers"].as_array().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["name"], "local");
        assert_eq!(servers[0]["env"][0]["name"], "TOKEN");
        assert_eq!(servers[1]["type"], "http");
        assert_eq!(servers[1]["headers"][0]["name"], "X-Key");
    }

    #[tokio::test]
    async fn bounded_line_reader_enforces_max_line_size() {
        let data = b"hello\nworld\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 64).await.unwrap().as_deref(),
            Some("hello\n")
        );
        assert_eq!(
            read_bounded_line(&mut reader, 64).await.unwrap().as_deref(),
            Some("world\n")
        );
        assert_eq!(read_bounded_line(&mut reader, 64).await.unwrap(), None);

        let oversized = [b'a'; 128];
        let mut reader2 = BufReader::new(&oversized[..]);
        let err = read_bounded_line(&mut reader2, 32).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
