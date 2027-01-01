//! End-to-end integration tests for `AcpClient`, `ClaudeStreamJsonAdapter`,
//! `AgentRunner`, `ToolPolicy`, `session/cancel`, MCP loopback port extraction,
//! and `FileAgentLogSink` running real subprocesses inside `cadre_sandbox::Sandbox`.
//!
//! Uses `harness = false` so `std::env::current_exe()` doubles as a zero-dependency,
//! cross-platform fake ACP / fake Claude server binary when `CADRE_FAKE_AGENT_MODE` is set.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use cadre_agent::{
    AgentCancelHandle, AgentEffort, AgentEvent, AgentRequest, AgentRunStatus, AgentRunner,
    AgentRunnerOptions, AntigravityProfileOptions, ClaudeAdapterOptions, ClaudeStreamJsonAdapter,
    CopilotProfileOptions, CostEstimator, FileAgentLogSink, GenericAcpOptions, McpServerSpec,
    RawStream, ToolPolicy, antigravity, copilot, generic_acp,
};
use cadre_sandbox::{
    ProcessGroup, Sandbox, SandboxMode, SandboxOptions, TimeoutAxis, TimeoutPolicy,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

// ============================================================================
// Fake ACP / Fake Claude worker mode (invoked inside Sandbox::spawn())
// ============================================================================

fn write_json_line(stdout: &mut impl Write, val: &Value) {
    let line = serde_json::to_string(val).expect("serialize JSON-RPC");
    writeln!(stdout, "{line}").expect("write stdout");
    stdout.flush().expect("flush stdout");
}

#[allow(clippy::too_many_lines)]
fn run_fake_acp_server(mode: &str) {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let mut lines = stdin.lock().lines();
    let mut last_new_session_params: Option<Value> = None;
    let mut set_config_calls: Vec<Value> = Vec::new();
    let mut permission_decision: Option<String> = None;

    while let Some(Ok(line)) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();

        match method {
            "initialize" => {
                if mode == "hang_initialize" {
                    let _ = writeln!(std::io::stderr(), "INIT_RECEIVED");
                    let _ = std::io::stderr().flush();
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }
                write_json_line(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": {
                                "name": format!("fake-{mode}"),
                                "version": "1.0.0"
                            },
                            "agentCapabilities": {
                                "mcpCapabilities": { "http": true },
                                "sessionCapabilities": {}
                            }
                        }
                    }),
                );
            }
            "session/new" => {
                last_new_session_params = msg.get("params").cloned();
                // If MCP loopback mode, actively connect to the advertised local HTTP MCP port
                // inside confinement to prove NetworkPolicy allowed that exact loopback port!
                if mode == "mcp_loopback"
                    && let Some(servers) =
                        msg.pointer("/params/mcpServers").and_then(Value::as_array)
                    && let Some(url) = servers
                        .first()
                        .and_then(|s| s.get("url"))
                        .and_then(Value::as_str)
                {
                    let addr = url
                        .trim_start_matches("http://")
                        .split('/')
                        .next()
                        .unwrap_or("");
                    let mut stream =
                        TcpStream::connect(addr).expect("connect to allowed MCP loopback port");
                    let _ = stream.write_all(b"PING");
                }

                write_json_line(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "sessionId": format!("sess-{mode}-001"),
                            "configOptions": [
                                {
                                    "id": "model",
                                    "name": "Model",
                                    "category": "model",
                                    "type": "select",
                                    "currentValue": "gpt-5",
                                    "options": [
                                        { "value": "gpt-5", "name": "GPT-5" },
                                        { "value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro" }
                                    ]
                                },
                                {
                                    "id": "reasoning_effort",
                                    "name": "Reasoning Effort",
                                    "category": "thought_level",
                                    "type": "select",
                                    "currentValue": "medium",
                                    "options": [
                                        { "value": "low", "name": "Low" },
                                        { "value": "medium", "name": "Medium" },
                                        { "value": "high", "name": "High" }
                                    ]
                                }
                            ]
                        }
                    }),
                );
            }
            "session/set_config_option" => {
                if let Some(params) = msg.get("params") {
                    set_config_calls.push(params.clone());
                }
                let config_id = msg
                    .pointer("/params/configId")
                    .and_then(Value::as_str)
                    .unwrap_or("reasoning_effort");
                let val = msg
                    .pointer("/params/value")
                    .and_then(Value::as_str)
                    .unwrap_or("high");
                write_json_line(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "configOptions": [
                                {
                                    "id": "model",
                                    "name": "Model",
                                    "category": "model",
                                    "type": "select",
                                    "currentValue": if config_id == "model" { val } else { "gpt-5" },
                                    "options": []
                                },
                                {
                                    "id": "reasoning_effort",
                                    "name": "Reasoning Effort",
                                    "category": "thought_level",
                                    "type": "select",
                                    "currentValue": if config_id == "reasoning_effort" { val } else { "medium" },
                                    "options": []
                                }
                            ]
                        }
                    }),
                );
            }
            "session/prompt" => {
                let session_id = msg
                    .pointer("/params/sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("sess-001");

                if mode == "hang_inactivity" {
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }

                if mode == "hang_progress" {
                    // Emit non-progress ACP stdout notifications faster than the inactivity budget
                    // so inactivity resets continuously while progress still expires.
                    for _ in 0..300 {
                        write_json_line(
                            &mut stdout,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "usage_update",
                                        "used": 1,
                                        "size": 100
                                    }
                                }
                            }),
                        );
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    return;
                }

                if mode == "hang_total" {
                    // Emit progress notifications faster than inactivity & progress budgets
                    // so only the total timeout fires.
                    for i in 0..300 {
                        write_json_line(
                            &mut stdout,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "agent_thought_chunk",
                                        "content": { "type": "text", "text": format!("step {i}") }
                                    }
                                }
                            }),
                        );
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    return;
                }

                if mode == "ignore_eof" {
                    write_json_line(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "completed before eof hang" }
                                }
                            }
                        }),
                    );
                    write_json_line(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "stopReason": "end_turn"
                            }
                        }),
                    );
                    // Ignore stdin EOF and stay alive until terminated by bounded reap grace.
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }

                if mode == "cancel" {
                    // Emit initial thought chunk, then wait for session/cancel notification.
                    write_json_line(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "agent_thought_chunk",
                                    "content": { "type": "text", "text": "Starting long task..." }
                                }
                            }
                        }),
                    );
                    for next_line in lines.by_ref() {
                        let Ok(nl) = next_line else { break };
                        if let Ok(nm) = serde_json::from_str::<Value>(nl.trim())
                            && nm.get("method").and_then(Value::as_str) == Some("session/cancel")
                        {
                            write_json_line(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "stopReason": "cancelled"
                                    }
                                }),
                            );
                            break;
                        }
                    }
                    continue;
                }

                // Emit thought chunk
                write_json_line(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_thought_chunk",
                                "content": { "type": "text", "text": "Checking policy and workspace." }
                            }
                        }
                    }),
                );

                // Request tool permission (read for copilot, execute for antigravity)
                let (tc_title, tc_kind) = if mode == "antigravity" {
                    ("Run cargo test", "execute")
                } else {
                    ("Read Cargo.toml", "read")
                };
                write_json_line(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 901,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": session_id,
                            "toolCall": {
                                "toolCallId": "tc-1",
                                "title": tc_title,
                                "kind": tc_kind,
                                "rawInput": { "path": "Cargo.toml" }
                            },
                            "options": [
                                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                                { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
                            ]
                        }
                    }),
                );

                // Read client's permission response
                if let Some(Ok(perm_line)) = lines.next()
                    && let Ok(perm_resp) = serde_json::from_str::<Value>(perm_line.trim())
                {
                    permission_decision = perm_resp
                        .pointer("/result/outcome/optionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }

                if permission_decision.as_deref() == Some("allow_once") {
                    write_json_line(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "tc-1",
                                    "title": tc_title,
                                    "kind": tc_kind,
                                    "status": "in_progress"
                                }
                            }
                        }),
                    );
                    write_json_line(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": "tc-1",
                                    "status": "completed"
                                }
                            }
                        }),
                    );
                }

                let summary = json!({
                    "mode": mode,
                    "permission": permission_decision,
                    "configCalls": set_config_calls.len(),
                    "interactive": last_new_session_params
                        .as_ref()
                        .and_then(|p| p.pointer("/_meta/github.com~1copilot/interactive")),
                    "agySystemAppend": last_new_session_params
                        .as_ref()
                        .and_then(|p| p.pointer("/_meta/antigravity/systemPrompt/append")),
                })
                .to_string();

                write_json_line(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": summary }
                            }
                        }
                    }),
                );

                let (usage, meta) = if mode == "antigravity" {
                    (
                        json!({
                            "inputTokens": 510,
                            "outputTokens": 32,
                            "cachedReadTokens": 200,
                            "cachedWriteTokens": 50,
                            "thoughtTokens": 64,
                            "totalTokens": 856
                        }),
                        json!({
                            "antigravity": {
                                "turnUsage": { "model": "gemini-2.5-pro", "turns": 1 }
                            }
                        }),
                    )
                } else {
                    (
                        json!({
                            "inputTokens": 320,
                            "outputTokens": 48,
                            "cachedReadTokens": 120,
                            "cachedWriteTokens": 0,
                            "thoughtTokens": 24,
                            "totalTokens": 512
                        }),
                        json!({
                            "github.com/copilot": {
                                "premiumRequests": 1,
                                "assistant.usage": { "model": "gpt-5", "cost": 0.0042 }
                            }
                        }),
                    )
                };

                write_json_line(
                    &mut stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "stopReason": "end_turn",
                            "usage": usage,
                            "_meta": meta
                        }
                    }),
                );
            }
            _ => {}
        }
    }
}

fn run_fake_claude_cli() {
    let mut prompt = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut prompt);
    let mut stdout = std::io::stdout().lock();
    let lines = [
        json!({"type":"system","subtype":"init","model":"claude-sonnet-4-6","session_id":"sess-c1"}),
        json!({"type":"assistant","message":{"id":"m1","model":"claude-sonnet-4-6","content":[{"type":"thinking","thinking":"Inspecting prompt."},{"type":"tool_use","id":"tu_1","name":"Read","input":{"file_path":"Cargo.toml"}}]}}),
        json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","is_error":false,"content":"ok"}]}}),
        json!({"type":"assistant","message":{"id":"m2","model":"claude-sonnet-4-6","content":[{"type":"text","text": format!("Echo: {}", prompt.trim())}]}}),
        json!({"type":"result","subtype":"success","is_error":false,"result": format!("Echo: {}", prompt.trim()),"model":"claude-sonnet-4-6","total_cost_usd":0.0123,"usage":{"input_tokens":100,"cache_read_input_tokens":50,"output_tokens":25}}),
    ];
    for line in &lines {
        write_json_line(&mut stdout, line);
    }
}

// ============================================================================
// Test helpers & E2E scenarios
// ============================================================================

fn test_sandbox(scratch_dir: &std::path::Path) -> Arc<Sandbox> {
    let require_confinement = std::env::var("CADRE_REQUIRE_CONFINEMENT").as_deref() == Ok("1");
    let opts = SandboxOptions::new(scratch_dir).mode(if require_confinement {
        SandboxMode::Auto
    } else {
        SandboxMode::Disabled
    });
    Arc::new(Sandbox::new(opts).expect("create sandbox"))
}

fn exe_path() -> String {
    std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned()
}

async fn test_copilot_acp_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let log_dir = dir.path().join("logs");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(copilot(CopilotProfileOptions {
        cli_command: Some(exe_path()),
        no_custom_instructions: true,
        resolve_auth_token: Some(Arc::new(|| Box::pin(async { Some("gho_test".into()) }))),
        ..Default::default()
    }));
    let mut opts = AgentRunnerOptions::single(adapter, sandbox);
    opts.log_sink = Some(Arc::new(FileAgentLogSink::new(&log_dir)));
    opts.cost_estimator = Some(Arc::new(CostEstimator::default()));
    let runner = AgentRunner::new(opts).unwrap();

    let mut req = AgentRequest::new("Inspect Cargo.toml", &work_dir);
    req.invocation_id = Some("e2e-copilot".into());
    req.effort = Some(AgentEffort::High);
    req.env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("copilot".into()));

    let mut events = Vec::new();
    let resp = runner
        .run(req, None, Some(|ev: AgentEvent| events.push(ev)))
        .await
        .expect("copilot ACP run");

    assert!(resp.ok, "expected ok response, got: {resp:?}");
    assert_eq!(resp.status, AgentRunStatus::Completed);
    assert_eq!(resp.model.as_deref(), Some("gpt-5"));
    assert!((resp.cost_usd.unwrap() - 0.0042).abs() < 1e-9);
    assert_eq!(resp.tool_calls.len(), 1);
    assert!(resp.tool_calls[0].ok);

    let usage = resp.usage.expect("usage present");
    assert_eq!(usage.input, 320);
    assert_eq!(usage.output, 48);
    assert_eq!(usage.cache_read, Some(120));
    assert_eq!(usage.thought, Some(24));
    assert_eq!(usage.total, 512);

    let summary: Value = serde_json::from_str(&resp.text).expect("summary JSON");
    assert_eq!(summary["permission"], "allow_once");
    assert_eq!(summary["configCalls"], 1);
    assert_eq!(summary["interactive"], false);

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Thinking { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolStart { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolEnd { ok: true, .. }))
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Usage { .. })));

    // Verify FileAgentLogSink wrote JSONL + meta.json
    let meta_text = tokio::fs::read_to_string(log_dir.join("e2e-copilot.meta.json"))
        .await
        .unwrap();
    let meta: Value = serde_json::from_str(&meta_text).unwrap();
    assert_eq!(meta["status"], "completed");
    assert_eq!(meta["inputTokens"], 320);
}

async fn test_antigravity_tool_policy_deny_and_meta() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(antigravity(AntigravityProfileOptions {
        cli_command: Some(exe_path()),
        resolve_auth: Some(Arc::new(|| Box::pin(async { None }))),
        ..Default::default()
    }));
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    let mut req = AgentRequest::new("Try running shell", &work_dir);
    req.system_prompt = Some("Return concise bullet points.".into());
    req.tools = Some(ToolPolicy {
        shell: Some(false),
        ..Default::default()
    });
    req.env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("antigravity".into()));

    let resp = runner
        .run::<fn(AgentEvent)>(req, None, None)
        .await
        .expect("antigravity ACP run");
    assert!(resp.ok, "unexpected failure: {resp:?}");
    assert_eq!(resp.model.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(resp.tool_calls.len(), 0);

    let summary: Value = serde_json::from_str(&resp.text).expect("summary JSON");
    assert_eq!(summary["permission"], "reject_once");
    assert_eq!(summary["agySystemAppend"], "Return concise bullet points.");

    let usage = resp.usage.expect("usage");
    assert_eq!(usage.input, 510);
    assert_eq!(usage.output, 32);
    assert_eq!(usage.cache_read, Some(200));
    assert_eq!(usage.cache_write, Some(50));
    assert_eq!(usage.thought, Some(64));
    assert_eq!(usage.total, 856);
}

async fn test_acp_graceful_session_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(
        generic_acp(GenericAcpOptions {
            name: Some("deepseek".into()),
            command: exe_path(),
            ..Default::default()
        })
        .unwrap(),
    );
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    let mut req = AgentRequest::new("Long running task", &work_dir);
    req.env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("cancel".into()));

    let (cancel_handle, _) = AgentCancelHandle::new();
    let mut stream = runner.stream(req, Some(cancel_handle.clone())).unwrap();

    // Wait for first thinking event proving prompt is actively executing, then cancel!
    let first_ev = tokio::time::timeout(Duration::from_secs(10), stream.next_event())
        .await
        .expect("timed out waiting for first event")
        .expect("expected event");
    assert!(matches!(first_ev, AgentEvent::Thinking { .. }));

    cancel_handle.cancel(Some("cancelled by test".into()));
    while stream.next_event().await.is_some() {}
    let resp = stream.finish().await.expect("finish after cancel");
    assert!(!resp.ok);
    assert_eq!(resp.status, AgentRunStatus::Cancelled);
    assert_eq!(
        resp.error.as_ref().map(|e| e.message.as_str()),
        Some("cancelled by test"),
        "graceful StopReason::Cancelled must preserve caller cancel_reason: {resp:?}"
    );
}

async fn test_acp_three_axis_timeouts() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(
        generic_acp(GenericAcpOptions {
            name: Some("acp-timeout".into()),
            command: exe_path(),
            ..Default::default()
        })
        .unwrap(),
    );
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    // 1. Inactivity timeout fires on silent hang.
    let mut req_inactivity = AgentRequest::new("hang silently", &work_dir);
    req_inactivity.env.insert(
        "CADRE_FAKE_AGENT_MODE".into(),
        Some("hang_inactivity".into()),
    );
    req_inactivity.timeout = Some(TimeoutPolicy::from_millis(
        Some(5_000),
        Some(200),
        Some(2_000),
    ));
    let resp_inactivity = tokio::time::timeout(
        Duration::from_secs(5),
        runner.run::<fn(AgentEvent)>(req_inactivity, None, None),
    )
    .await
    .expect("inactivity timeout should unblock ACP execution promptly")
    .expect("run result");
    assert!(!resp_inactivity.ok);
    assert_eq!(resp_inactivity.status, AgentRunStatus::TimedOut);
    assert_eq!(resp_inactivity.timeout_axis, Some(TimeoutAxis::Inactivity));

    // 2. Progress timeout fires when server sends only non-progress ACP stdout traffic
    //    (proving stdout traffic resets inactivity without resetting progress).
    let mut req_progress = AgentRequest::new("non-progress traffic", &work_dir);
    req_progress
        .env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("hang_progress".into()));
    req_progress.timeout = Some(TimeoutPolicy::from_millis(
        Some(5_000),
        Some(250),
        Some(450),
    ));
    let resp_progress = tokio::time::timeout(
        Duration::from_secs(5),
        runner.run::<fn(AgentEvent)>(req_progress, None, None),
    )
    .await
    .expect("progress timeout should unblock ACP execution promptly")
    .expect("run result");
    assert!(!resp_progress.ok);
    assert_eq!(resp_progress.status, AgentRunStatus::TimedOut);
    assert_eq!(resp_progress.timeout_axis, Some(TimeoutAxis::Progress));

    // 3. Total timeout fires even while server continuously emits progress events.
    let mut req_total = AgentRequest::new("continuous progress", &work_dir);
    req_total
        .env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("hang_total".into()));
    req_total.timeout = Some(TimeoutPolicy::from_millis(Some(450), Some(300), Some(300)));
    let resp_total = tokio::time::timeout(
        Duration::from_secs(5),
        runner.run::<fn(AgentEvent)>(req_total, None, None),
    )
    .await
    .expect("total timeout should unblock ACP execution promptly")
    .expect("run result");
    assert!(!resp_total.ok);
    assert_eq!(resp_total.status, AgentRunStatus::TimedOut);
    assert_eq!(resp_total.timeout_axis, Some(TimeoutAxis::Total));
}

async fn test_acp_pre_prompt_cancel_during_initialize() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(
        generic_acp(GenericAcpOptions {
            name: Some("acp-init-cancel".into()),
            command: exe_path(),
            ..Default::default()
        })
        .unwrap(),
    );
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    let mut req = AgentRequest::new("Never reaches prompt", &work_dir);
    req.env.insert(
        "CADRE_FAKE_AGENT_MODE".into(),
        Some("hang_initialize".into()),
    );

    let (cancel_handle, _) = AgentCancelHandle::new();
    let mut stream = runner.stream(req, Some(cancel_handle.clone())).unwrap();

    // Wait for stderr sentinel proving the child is blocked inside `initialize`.
    let saw_init = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = stream.next_event().await {
            if let AgentEvent::Raw {
                stream: RawStream::Stderr,
                text,
            } = ev
                && text.contains("INIT_RECEIVED")
            {
                return true;
            }
        }
        false
    })
    .await
    .expect("timed out waiting for initialize sentinel");
    assert!(saw_init);

    cancel_handle.cancel(Some("cancelled during initialize".into()));
    let resp = tokio::time::timeout(Duration::from_secs(5), async {
        while stream.next_event().await.is_some() {}
        stream.finish().await
    })
    .await
    .expect("pre-prompt cancel must abort initialize promptly")
    .expect("finish result");

    assert!(!resp.ok);
    assert_eq!(resp.status, AgentRunStatus::Cancelled);
    assert_eq!(
        resp.error.as_ref().map(|e| e.message.as_str()),
        Some("cancelled during initialize")
    );
}

async fn test_acp_server_ignoring_eof_after_end_turn_completes_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(
        generic_acp(GenericAcpOptions {
            name: Some("acp-ignore-eof".into()),
            command: exe_path(),
            ..Default::default()
        })
        .unwrap(),
    );
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    let mut req = AgentRequest::new("Complete and ignore EOF", &work_dir);
    req.env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("ignore_eof".into()));

    let resp = tokio::time::timeout(
        Duration::from_secs(8),
        runner.run::<fn(AgentEvent)>(req, None, None),
    )
    .await
    .expect("EOF reap grace must reap server ignoring stdin EOF")
    .expect("run result");

    assert!(resp.ok, "expected Completed despite ignored EOF: {resp:?}");
    assert_eq!(resp.status, AgentRunStatus::Completed);
    assert_eq!(resp.text, "completed before eof hang");
}

async fn test_dropping_agent_event_stream_mid_run_terminates_child() {
    let dir = tempfile::tempdir().unwrap();
    let group = ProcessGroup::new();
    let require_confinement = std::env::var("CADRE_REQUIRE_CONFINEMENT").as_deref() == Ok("1");
    let sandbox = Arc::new(
        Sandbox::new(
            SandboxOptions::new(dir.path().join("scratch"))
                .mode(if require_confinement {
                    SandboxMode::Auto
                } else {
                    SandboxMode::Disabled
                })
                .process_group(group.clone()),
        )
        .expect("create sandbox with process group"),
    );
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(
        generic_acp(GenericAcpOptions {
            name: Some("acp-drop".into()),
            command: exe_path(),
            ..Default::default()
        })
        .unwrap(),
    );
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    let mut req = AgentRequest::new("Hang until stream dropped", &work_dir);
    req.env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("cancel".into()));

    let mut stream = runner.stream(req, None).unwrap();
    let first_ev = tokio::time::timeout(Duration::from_secs(5), stream.next_event())
        .await
        .expect("timed out waiting for first thinking event")
        .expect("expected thinking event");
    assert!(matches!(first_ev, AgentEvent::Thinking { .. }));
    assert_eq!(
        group.active_count(),
        1,
        "child should be active while stream is live"
    );

    // Abandon the stream mid-run without calling finish() or cancel().
    drop(stream);

    let terminated = tokio::time::timeout(Duration::from_secs(5), async {
        while group.active_count() > 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(
        terminated.is_ok(),
        "dropping AgentEventStream mid-run must cancel and terminate the child promptly (active={})",
        group.active_count()
    );
}

async fn test_mcp_loopback_port_allowed_under_confinement() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accept_task = tokio::spawn(async move {
        let (_sock, _) = listener.accept().await.unwrap();
        true
    });

    let adapter = Arc::new(
        generic_acp(GenericAcpOptions {
            name: Some("acp-mcp".into()),
            command: exe_path(),
            ..Default::default()
        })
        .unwrap(),
    );
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    let mut req = AgentRequest::new("Connect to local MCP", &work_dir);
    req.mcp_servers.insert(
        "verify".into(),
        McpServerSpec::Http {
            url: format!("http://127.0.0.1:{port}/mcp"),
            headers: BTreeMap::new(),
        },
    );
    req.env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("mcp_loopback".into()));

    let resp = runner
        .run::<fn(AgentEvent)>(req, None, None)
        .await
        .expect("acp mcp run");
    assert!(resp.ok, "expected ok with local MCP port, got: {resp:?}");
    let connected = tokio::time::timeout(Duration::from_secs(5), accept_task)
        .await
        .expect("loopback accept timeout")
        .unwrap();
    assert!(connected);
}

async fn test_fake_claude_cli_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = test_sandbox(&dir.path().join("scratch"));
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let adapter = Arc::new(ClaudeStreamJsonAdapter::new(ClaudeAdapterOptions {
        cli_command: Some(exe_path()),
        ..Default::default()
    }));
    let runner = AgentRunner::new(AgentRunnerOptions::single(adapter, sandbox)).unwrap();

    let mut req = AgentRequest::new("Hello from stdin!", &work_dir);
    req.env
        .insert("CADRE_FAKE_AGENT_MODE".into(), Some("claude".into()));

    let mut events = Vec::new();
    let resp = runner
        .run(req, None, Some(|ev: AgentEvent| events.push(ev)))
        .await
        .expect("claude e2e run");

    assert!(resp.ok, "expected ok claude run: {resp:?}");
    assert_eq!(resp.adapter, "claude");
    assert_eq!(resp.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(resp.text, "Echo: Hello from stdin!");
    assert!((resp.cost_usd.unwrap() - 0.0123).abs() < 1e-9);
    let usage = resp.usage.expect("usage");
    assert_eq!(usage.input, 150);
    assert_eq!(usage.fresh_input, Some(100));
    assert_eq!(usage.cache_read, Some(50));
    assert_eq!(usage.output, 25);
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].name, "Read");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Thinking { .. }))
    );
}

fn main() {
    if let Ok(mode) = std::env::var("CADRE_FAKE_AGENT_MODE") {
        if mode == "claude" {
            run_fake_claude_cli();
        } else {
            run_fake_acp_server(&mode);
        }
        return;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async {
        test_copilot_acp_e2e().await;
        test_antigravity_tool_policy_deny_and_meta().await;
        test_acp_graceful_session_cancel().await;
        test_acp_three_axis_timeouts().await;
        test_acp_pre_prompt_cancel_during_initialize().await;
        test_acp_server_ignoring_eof_after_end_turn_completes_cleanly().await;
        test_dropping_agent_event_stream_mid_run_terminates_child().await;
        test_mcp_loopback_port_allowed_under_confinement().await;
        test_fake_claude_cli_e2e().await;
    });
}
