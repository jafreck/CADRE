//! End-to-end integration tests for `cadre-agent` running a deterministic fake ACP
//! agent binary inside real `cadre-sandbox` OS confinement.
//!
//! This test binary doubles as the fake ACP worker when `CADRE_FAKE_ACP_WORKER=1` is set
//! in the child environment, giving zero external interpreter dependencies across Linux,
//! macOS, and Windows.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cadre_agent::{
    AcpLaunchConfig, AgentErrorKind, AgentEvent, AgentRunRequest, AgentRunner, McpServerSpec,
    ToolPolicy,
};
use cadre_sandbox::{
    DriverKind, FsPolicy, NetworkMode, Sandbox, SandboxConfig, SandboxMode, TimeoutAxis,
    TimeoutPolicy, canonicalize_existing, remove_tree_force,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type TestCase = (&'static str, fn(&tokio::runtime::Runtime));

fn main() {
    if std::env::var("CADRE_FAKE_ACP_WORKER").as_deref() == Ok("1") {
        fake_acp_worker::run();
        return;
    }

    let filter: Option<String> = std::env::args().skip(1).find(|arg| !arg.starts_with('-'));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let tests: Vec<TestCase> = vec![
        ("streaming_text_thinking_tools_and_usage", |rt| {
            rt.block_on(test_streaming_text_thinking_tools_and_usage());
        }),
        ("declarative_tool_policy_and_unsupported_rpc", |rt| {
            rt.block_on(test_declarative_tool_policy_and_unsupported_rpc());
        }),
        ("cooperative_session_cancel", |rt| {
            rt.block_on(test_cooperative_session_cancel());
        }),
        ("unresponsive_agent_force_kill_on_cancel", |rt| {
            rt.block_on(test_unresponsive_agent_force_kill_on_cancel());
        }),
        ("three_axis_timeouts_inactivity_progress_total", |rt| {
            rt.block_on(test_three_axis_timeouts());
        }),
        ("direct_to_disk_jsonl_log_file", |rt| {
            rt.block_on(test_direct_to_disk_jsonl_log_file());
        }),
        ("shared_rate_limit_gate_and_retry_after", |rt| {
            rt.block_on(test_shared_rate_limit_gate_and_retry_after());
        }),
        ("os_confinement_blocks_outside_writes", |rt| {
            rt.block_on(test_os_confinement_blocks_outside_writes());
        }),
    ];

    let mut passed = 0usize;
    let mut failed = 0usize;

    for (name, test_fn) in tests {
        if let Some(ref f) = filter
            && !name.contains(f.as_str())
        {
            continue;
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test_fn(&rt)));
        match outcome {
            Ok(()) => {
                println!("test {name} ... ok");
                passed += 1;
            }
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic");
                eprintln!("test {name} ... FAILED: {msg}");
                failed += 1;
            }
        }
    }

    println!("\ntest result: {passed} passed; {failed} failed");
    if failed > 0 {
        std::process::exit(1);
    }
}

struct TestEnv {
    root: PathBuf,
    work_dir: PathBuf,
    scratch_dir: PathBuf,
    exe_path: PathBuf,
    exe_dir: PathBuf,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let raw_root =
            std::env::temp_dir().join(format!("cadre-agent-e2e-{tag}-{}", Uuid::new_v4()));
        let work_dir = raw_root.join("work");
        let scratch_dir = raw_root.join("scratch");
        fs::create_dir_all(&work_dir).expect("create work dir");
        fs::create_dir_all(&scratch_dir).expect("create scratch dir");
        let root = canonicalize_existing(&raw_root).expect("canonicalize root");
        let work_dir = canonicalize_existing(&work_dir).expect("canonicalize work dir");
        let scratch_dir = canonicalize_existing(&scratch_dir).expect("canonicalize scratch dir");
        let exe_path =
            canonicalize_existing(&std::env::current_exe().expect("resolve current_exe"))
                .expect("canonicalize current_exe");
        let exe_dir = exe_path.parent().expect("current_exe parent").to_path_buf();

        Self {
            root,
            work_dir,
            scratch_dir,
            exe_path,
            exe_dir,
        }
    }

    fn sandbox_config(&self) -> SandboxConfig {
        let require_confinement = std::env::var("CADRE_REQUIRE_CONFINEMENT").as_deref() == Ok("1");
        let auto_cfg = SandboxConfig {
            mode: SandboxMode::Auto,
            fs_policy: FsPolicy {
                read_roots: vec![self.exe_dir.clone()],
                write_roots: vec![self.work_dir.clone()],
                deny_write_roots: Vec::new(),
            },
            scratch_base_dir: self.scratch_dir.clone(),
            network: NetworkMode::None,
            ..SandboxConfig::default()
        };

        if require_confinement {
            let sb = Sandbox::new(auto_cfg.clone())
                .expect("CADRE_REQUIRE_CONFINEMENT=1 requires a working native confinement driver");
            assert_ne!(
                sb.driver(),
                DriverKind::Disabled,
                "CADRE_REQUIRE_CONFINEMENT=1 must not use Disabled driver"
            );
            return auto_cfg;
        }

        if Sandbox::new(auto_cfg.clone()).is_ok() {
            auto_cfg
        } else {
            SandboxConfig {
                mode: SandboxMode::Disabled,
                ..auto_cfg
            }
        }
    }

    fn launch(&self, scenario: &str) -> AcpLaunchConfig {
        AcpLaunchConfig::new(
            self.exe_path.to_string_lossy().into_owned(),
            self.work_dir.clone(),
        )
        .with_env("CADRE_FAKE_ACP_WORKER", "1")
        .with_env("CADRE_FAKE_ACP_SCENARIO", scenario)
        .with_network(NetworkMode::None)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = remove_tree_force(&self.root);
    }
}

async fn test_streaming_text_thinking_tools_and_usage() {
    let env = TestEnv::new("stream");
    let mut launch = env
        .launch("stream_full")
        .with_model("fake-model-v1")
        .with_effort("high")
        .with_system_prompt("Be deterministic.");
    launch.mcp_servers.push(McpServerSpec::Http {
        name: "docs".to_string(),
        url: "https://docs.example.test/mcp".to_string(),
        headers: BTreeMap::from([("X-Test".to_string(), "1".to_string())]),
    });

    let req = AgentRunRequest {
        sandbox: env.sandbox_config(),
        acp_launch: launch,
        prompt: "Summarize the project".to_string(),
        invocation_id: Some("inv-stream-1".to_string()),
    };

    let (tx, mut rx) = mpsc::channel(64);
    let collector = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        events
    });

    let runner = AgentRunner::new();
    let resp = runner
        .run_streaming(req, CancellationToken::new(), tx)
        .await
        .expect("agent run succeeds");
    let events = collector.await.expect("collect events");

    assert!(resp.ok, "unexpected failure: {resp:?}");
    assert_eq!(
        resp.text,
        "Hello from fake ACP! [model=fake-model-v1 effort=high mcp=1]"
    );
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(resp.model.as_deref(), Some("fake-model-v1"));
    assert_eq!(resp.exit_code, Some(0));

    // Usage aggregated across both streaming usage_update and final prompt result.
    assert_eq!(resp.usage.input_tokens, 150);
    assert_eq!(resp.usage.output_tokens, 60);
    assert_eq!(resp.usage.cache_read_tokens, 25);
    assert_eq!(resp.usage.cache_write_tokens, 10);
    assert_eq!(resp.usage.total_tokens, 245);
    let model_usage = resp
        .usage
        .by_model
        .get("fake-model-v1")
        .expect("per-model usage");
    assert_eq!(model_usage.total_tokens, 245);

    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "tc-1");
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].status, "completed");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Thinking { .. }))
    );
    assert!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::AssistantText { .. }))
            .count()
            >= 2
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolStart { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolEnd { .. }))
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Usage { .. })));
}

async fn test_declarative_tool_policy_and_unsupported_rpc() {
    let env = TestEnv::new("policy");
    let runner = AgentRunner::new();

    // Case A: read_only = true strictly denies bash/write_file even when bash is in allow!
    let launch_ro = env
        .launch("permission_negotiation")
        .with_tool_policy(ToolPolicy {
            shell: Some(true),
            write: Some(true),
            delegate: None,
            read_only: true,
            allow: vec!["bash".to_string(), "read_file".to_string()],
            deny: Vec::new(),
        });
    let (tx, mut rx) = mpsc::channel(64);
    let collector = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        events
    });

    let resp_ro = runner
        .run_streaming(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: launch_ro,
                prompt: "check tools".to_string(),
                invocation_id: None,
            },
            CancellationToken::new(),
            tx,
        )
        .await
        .expect("read_only run succeeds");
    let events_ro = collector.await.expect("collect events");

    assert!(resp_ro.ok, "unexpected failure: {resp_ro:?}");
    assert_eq!(
        resp_ro.text,
        "read=allow-once write=reject-once bash=reject-once fs_err=-32601"
    );

    let decisions: Vec<(&str, bool)> = events_ro
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::PermissionDecision {
                tool_name, allowed, ..
            } => Some((tool_name.as_str(), *allowed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        decisions,
        vec![("read_file", true), ("write_file", false), ("bash", false)]
    );

    // Case B: deny always wins over allow = ["*"] while write_file is allowed.
    let launch_deny = env
        .launch("permission_negotiation")
        .with_tool_policy(ToolPolicy {
            allow: vec!["*".to_string()],
            deny: vec!["bash".to_string()],
            ..ToolPolicy::default()
        });
    let resp_deny = runner
        .run(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: launch_deny,
                prompt: "check deny".to_string(),
                invocation_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("deny run succeeds");
    assert!(resp_deny.ok);
    assert_eq!(
        resp_deny.text,
        "read=allow-once write=allow-once bash=reject-once fs_err=-32601"
    );
}

async fn test_cooperative_session_cancel() {
    let env = TestEnv::new("coop-cancel");
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();

    let (tx, mut rx) = mpsc::channel(32);
    let trigger_task = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::AssistantText { .. }) {
                cancel_trigger.cancel();
            }
        }
    });

    let start = Instant::now();
    let runner = AgentRunner::new();
    let resp = runner
        .run_streaming(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: env.launch("cooperative_cancel"),
                prompt: "wait for cancel".to_string(),
                invocation_id: None,
            },
            cancel,
            tx,
        )
        .await
        .expect("cooperative cancel returns response");
    let _ = trigger_task.await;

    assert!(!resp.ok);
    assert!(resp.cancelled);
    assert_eq!(resp.error_kind, Some(AgentErrorKind::Cancelled));
    assert_eq!(
        resp.exit_code,
        Some(0),
        "cooperative agent should exit cleanly"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "cooperative cancel took too long: {:?}",
        start.elapsed()
    );
}

async fn test_unresponsive_agent_force_kill_on_cancel() {
    let env = TestEnv::new("force-cancel");
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();

    let (tx, mut rx) = mpsc::channel(32);
    let trigger_task = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::AssistantText { .. }) {
                cancel_trigger.cancel();
            }
        }
    });

    let launch = env
        .launch("unresponsive_cancel")
        .with_timeout(TimeoutPolicy {
            kill_grace_ms: 150,
            ..TimeoutPolicy::default()
        });

    let start = Instant::now();
    let runner = AgentRunner::new();
    let resp = runner
        .run_streaming(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: launch,
                prompt: "hang forever".to_string(),
                invocation_id: None,
            },
            cancel,
            tx,
        )
        .await
        .expect("force cancel returns response");
    let _ = trigger_task.await;

    assert!(!resp.ok);
    assert!(resp.cancelled);
    assert_eq!(resp.error_kind, Some(AgentErrorKind::Cancelled));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "unresponsive agent force-kill took too long: {:?}",
        start.elapsed()
    );
}

async fn test_three_axis_timeouts() {
    let env = TestEnv::new("timeouts");
    let runner = AgentRunner::new();

    // 1. Inactivity timeout
    let resp_inactivity = runner
        .run(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: env
                    .launch("timeout_inactivity")
                    .with_timeout(TimeoutPolicy {
                        inactivity_ms: Some(150),
                        total_ms: Some(5_000),
                        kill_grace_ms: 100,
                        ..TimeoutPolicy::default()
                    }),
                prompt: "silent".to_string(),
                invocation_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("inactivity timeout returns response");
    assert!(!resp_inactivity.ok);
    assert_eq!(resp_inactivity.timed_out, Some(TimeoutAxis::Inactivity));
    assert_eq!(resp_inactivity.error_kind, Some(AgentErrorKind::Timeout));

    // 2. Progress timeout (agent emits non-progress `plan` notifications every 30ms so
    //    stdout activity stays alive, proving progress_ms fires independently!)
    let resp_progress = runner
        .run(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: env.launch("timeout_progress").with_timeout(TimeoutPolicy {
                    inactivity_ms: Some(600),
                    progress_ms: Some(180),
                    total_ms: Some(5_000),
                    kill_grace_ms: 100,
                    ..TimeoutPolicy::default()
                }),
                prompt: "only raw updates".to_string(),
                invocation_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("progress timeout returns response");
    assert!(!resp_progress.ok);
    assert_eq!(resp_progress.timed_out, Some(TimeoutAxis::Progress));
    assert_eq!(resp_progress.error_kind, Some(AgentErrorKind::Timeout));

    // 3. Total timeout (agent streams text continuously, resetting inactivity & progress)
    let resp_total = runner
        .run(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: env.launch("timeout_total").with_timeout(TimeoutPolicy {
                    inactivity_ms: Some(1_000),
                    progress_ms: Some(1_000),
                    total_ms: Some(200),
                    kill_grace_ms: 100,
                    ..TimeoutPolicy::default()
                }),
                prompt: "endless stream".to_string(),
                invocation_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("total timeout returns response");
    assert!(!resp_total.ok);
    assert_eq!(resp_total.timed_out, Some(TimeoutAxis::Total));
    assert_eq!(resp_total.error_kind, Some(AgentErrorKind::Timeout));
}

async fn test_direct_to_disk_jsonl_log_file() {
    let env = TestEnv::new("log-file");
    let log_path = env.root.join("logs").join("run.jsonl");

    let launch = env.launch("stream_full").with_log_file(&log_path);
    let runner = AgentRunner::new();
    let resp = runner
        .run(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: launch,
                prompt: "write jsonl".to_string(),
                invocation_id: Some("inv-log-42".to_string()),
            },
            CancellationToken::new(),
        )
        .await
        .expect("log run succeeds");
    assert!(resp.ok);

    let raw = fs::read_to_string(&log_path).expect("read JSONL log file");
    let parsed: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSONL line"))
        .collect();
    assert!(
        parsed.len() >= 5,
        "expected >= 5 JSONL records, got {}",
        parsed.len()
    );
    assert!(parsed.iter().all(|v| v["invocationId"] == "inv-log-42"));
    assert!(parsed.iter().all(|v| v["tsMs"].as_u64().unwrap_or(0) > 0));

    let event_types: Vec<&str> = parsed
        .iter()
        .filter_map(|v| v["event"]["type"].as_str())
        .collect();
    assert!(event_types.contains(&"thinking"));
    assert!(event_types.contains(&"assistantText"));
    assert!(event_types.contains(&"toolStart"));
    assert!(event_types.contains(&"toolEnd"));
    assert!(event_types.contains(&"usage"));
}

async fn test_shared_rate_limit_gate_and_retry_after() {
    let env = TestEnv::new("rate-limit");
    let runner = AgentRunner::new();
    let key = "shared-fake-bucket";

    // First call triggers 429 rate-limit error with retryAfterMs = 220.
    let first = runner
        .run(
            AgentRunRequest {
                sandbox: env.sandbox_config(),
                acp_launch: env.launch("rate_limit_error").with_rate_limit_key(key),
                prompt: "hit rate limit".to_string(),
                invocation_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("rate-limited run returns structured response");

    assert!(!first.ok);
    assert_eq!(first.error_kind, Some(AgentErrorKind::RateLimit));
    assert_eq!(first.retry_after_ms, Some(220));
    assert!(first.stderr.contains("429"));
    assert!(runner.rate_limit_gate().remaining(key).is_some());

    // Two concurrent follow-up runs on clones of the same runner must both wait out the
    // shared cooldown before executing and succeeding.
    let start = Instant::now();
    let r1 = runner.clone();
    let r2 = runner.clone();
    let req1 = AgentRunRequest {
        sandbox: env.sandbox_config(),
        acp_launch: env.launch("stream_full").with_rate_limit_key(key),
        prompt: "after cooldown 1".to_string(),
        invocation_id: None,
    };
    let req2 = AgentRunRequest {
        sandbox: env.sandbox_config(),
        acp_launch: env.launch("stream_full").with_rate_limit_key(key),
        prompt: "after cooldown 2".to_string(),
        invocation_id: None,
    };

    let (out_a, out_b) = tokio::join!(
        r1.run(req1, CancellationToken::new()),
        r2.run(req2, CancellationToken::new()),
    );
    let elapsed = start.elapsed();

    assert!(out_a.expect("follow-up 1").ok);
    assert!(out_b.expect("follow-up 2").ok);
    assert!(
        elapsed >= Duration::from_millis(160),
        "expected concurrent runs to wait for shared cooldown, elapsed={elapsed:?}"
    );
}

async fn test_os_confinement_blocks_outside_writes() {
    let env = TestEnv::new("confinement");
    let ro_dir_raw = env.root.join("readonly");
    fs::create_dir_all(&ro_dir_raw).expect("create readonly dir");
    let ro_dir = canonicalize_existing(&ro_dir_raw).expect("canonicalize readonly dir");

    let allowed_file = env.work_dir.join("allowed.txt");
    let forbidden_file = ro_dir.join("escaped.txt");

    let mut sb_cfg = env.sandbox_config();
    sb_cfg.fs_policy.read_roots.push(ro_dir.clone());
    let sb = Sandbox::new(sb_cfg.clone()).expect("build sandbox");
    let confined = sb.driver() != DriverKind::Disabled;

    let launch = env
        .launch("confinement_probe")
        .with_env(
            "CADRE_ALLOWED_FILE",
            allowed_file.to_string_lossy().into_owned(),
        )
        .with_env(
            "CADRE_FORBIDDEN_FILE",
            forbidden_file.to_string_lossy().into_owned(),
        );

    let runner = AgentRunner::new();
    let resp = runner
        .run(
            AgentRunRequest {
                sandbox: sb_cfg,
                acp_launch: launch,
                prompt: "probe confinement".to_string(),
                invocation_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("confinement probe run");

    assert!(resp.ok, "unexpected failure: {resp:?}");
    assert_eq!(
        fs::read_to_string(&allowed_file).expect("allowed file written"),
        "ok"
    );

    if confined {
        assert!(
            !forbidden_file.exists(),
            "OS confinement ({:?}) failed to block write to {}",
            sb.driver(),
            forbidden_file.display()
        );
        assert!(
            resp.text.contains("allowed=ok forbidden=denied"),
            "unexpected probe text: {}",
            resp.text
        );
    }
}

/// Deterministic fake ACP agent worker speaking JSON-RPC 2.0 NDJSON over `stdin`/`stdout`.
mod fake_acp_worker {
    use std::fs;
    use std::io::{self, BufRead, Write};
    use std::thread;
    use std::time::Duration;

    use serde_json::{Value, json};

    pub fn run() {
        let scenario = std::env::var("CADRE_FAKE_ACP_SCENARIO").unwrap_or_default();
        let stdin = io::stdin();
        let mut lines = stdin.lock().lines();
        let mut stdout = io::stdout();

        let mut model = String::new();
        let mut effort = String::new();
        let mut mcp_count = 0usize;

        while let Some(Ok(line)) = lines.next() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let id = msg.get("id").cloned();

            match method {
                "initialize" => {
                    send(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "fake-acp", "version": "0.1.0" },
                            },
                        }),
                    );
                }
                "session/new" => {
                    if let Some(params) = msg.get("params") {
                        mcp_count = params
                            .get("mcpServers")
                            .and_then(Value::as_array)
                            .map_or(0, Vec::len);
                        if let Some(meta) = params.get("_meta") {
                            if let Some(m) = meta.get("model").and_then(Value::as_str) {
                                model = m.to_string();
                            }
                            if let Some(e) = meta.get("effort").and_then(Value::as_str) {
                                effort = e.to_string();
                            }
                        }
                    }
                    send(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": "sess-fake-1",
                                "models": {
                                    "currentModelId": if model.is_empty() { "fake-default" } else { &model }
                                }
                            },
                        }),
                    );
                }
                "session/prompt" => {
                    handle_prompt(
                        &scenario,
                        id.as_ref(),
                        &model,
                        &effort,
                        mcp_count,
                        &mut lines,
                        &mut stdout,
                    );
                    break;
                }
                _ => {}
            }
        }
    }

    fn handle_prompt<R: BufRead>(
        scenario: &str,
        prompt_id: Option<&Value>,
        model: &str,
        effort: &str,
        mcp_count: usize,
        lines: &mut io::Lines<R>,
        stdout: &mut io::Stdout,
    ) {
        match scenario {
            "stream_full" => run_stream_full(prompt_id, model, effort, mcp_count, stdout),
            "permission_negotiation" => run_permission_negotiation(prompt_id, lines, stdout),
            "cooperative_cancel" => run_cooperative_cancel(prompt_id, lines, stdout),
            "unresponsive_cancel" => {
                send_update(
                    stdout,
                    &json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "stuck..." }
                    }),
                );
                thread::sleep(Duration::from_secs(30));
            }
            "timeout_inactivity" => thread::sleep(Duration::from_secs(30)),
            "timeout_progress" => {
                for step in 0..200 {
                    send_update(
                        stdout,
                        &json!({
                            "sessionUpdate": "plan",
                            "entries": [{ "content": format!("heartbeat {step}") }]
                        }),
                    );
                    thread::sleep(Duration::from_millis(30));
                }
            }
            "timeout_total" => {
                for step in 0..200 {
                    send_update(
                        stdout,
                        &json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("{step} ") }
                        }),
                    );
                    thread::sleep(Duration::from_millis(30));
                }
            }
            "rate_limit_error" => {
                eprintln!("HTTP 429 Too Many Requests; Retry-After: 0.25");
                send(
                    stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": prompt_id,
                        "error": {
                            "code": -32029,
                            "message": "Rate limit exceeded",
                            "data": { "retryAfterMs": 220 }
                        }
                    }),
                );
            }
            "confinement_probe" => run_confinement_probe(prompt_id, stdout),
            other => {
                send(
                    stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": prompt_id,
                        "error": {
                            "code": -32602,
                            "message": format!("unknown scenario: {other}")
                        }
                    }),
                );
            }
        }
    }

    fn run_stream_full(
        prompt_id: Option<&Value>,
        model: &str,
        effort: &str,
        mcp_count: usize,
        stdout: &mut io::Stdout,
    ) {
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "Inspecting workspace..." }
            }),
        );
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-1",
                "title": "read_file",
                "kind": "read",
                "rawInput": { "path": "README.md" }
            }),
        );
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-1",
                "status": "in_progress"
            }),
        );
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-1",
                "status": "completed",
                "rawOutput": { "bytes": 42 }
            }),
        );
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Hello from fake ACP! " }
            }),
        );
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!("[model={model} effort={effort} mcp={mcp_count}]")
                }
            }),
        );
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "usage_update",
                "usage": {
                    "inputTokens": 100,
                    "outputTokens": 40,
                    "cacheReadTokens": 25,
                    "cacheWriteTokens": 10
                }
            }),
        );
        send(
            stdout,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt_id,
                "result": {
                    "stopReason": "end_turn",
                    "usage": {
                        "inputTokens": 50,
                        "outputTokens": 20
                    }
                }
            }),
        );
    }

    fn run_permission_negotiation<R: BufRead>(
        prompt_id: Option<&Value>,
        lines: &mut io::Lines<R>,
        stdout: &mut io::Stdout,
    ) {
        let r1 = request_permission(stdout, lines, 101, "read_file", "read");
        let r2 = request_permission(stdout, lines, 102, "write_file", "edit");
        let r3 = request_permission(stdout, lines, 103, "bash", "execute");

        // Also test unsupported host RPC `fs/read_text_file` -> must get -32601.
        send(
            stdout,
            &json!({
                "jsonrpc": "2.0",
                "id": 104,
                "method": "fs/read_text_file",
                "params": { "path": "/etc/hosts" }
            }),
        );
        let fs_resp = read_next_json(lines);
        let fs_err = fs_resp
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_i64)
            .unwrap_or(0);

        send_update(
            stdout,
            &json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!("read={r1} write={r2} bash={r3} fs_err={fs_err}")
                }
            }),
        );
        send(
            stdout,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt_id,
                "result": { "stopReason": "end_turn" }
            }),
        );
    }

    fn run_cooperative_cancel<R: BufRead>(
        prompt_id: Option<&Value>,
        lines: &mut io::Lines<R>,
        stdout: &mut io::Stdout,
    ) {
        send_update(
            stdout,
            &json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "working..." }
            }),
        );
        for line in lines.map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v.get("method").and_then(Value::as_str) == Some("session/cancel")
            {
                send(
                    stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": prompt_id,
                        "result": { "stopReason": "cancelled" }
                    }),
                );
                return;
            }
        }
    }

    fn run_confinement_probe(prompt_id: Option<&Value>, stdout: &mut io::Stdout) {
        let allowed_path = std::env::var("CADRE_ALLOWED_FILE").unwrap_or_default();
        let forbidden_path = std::env::var("CADRE_FORBIDDEN_FILE").unwrap_or_default();

        let allowed_status = if fs::write(&allowed_path, "ok").is_ok() {
            "ok"
        } else {
            "failed"
        };
        let forbidden_status = if fs::write(&forbidden_path, "escape").is_ok() {
            "escaped"
        } else {
            "denied"
        };

        send_update(
            stdout,
            &json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!("allowed={allowed_status} forbidden={forbidden_status}")
                }
            }),
        );
        send(
            stdout,
            &json!({
                "jsonrpc": "2.0",
                "id": prompt_id,
                "result": { "stopReason": "end_turn" }
            }),
        );
    }

    fn request_permission<R: BufRead>(
        stdout: &mut io::Stdout,
        lines: &mut io::Lines<R>,
        req_id: u64,
        tool_name: &str,
        kind: &str,
    ) -> String {
        send(
            stdout,
            &json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sess-fake-1",
                    "toolCall": {
                        "toolCallId": format!("perm-{req_id}"),
                        "title": tool_name,
                        "kind": kind
                    },
                    "options": [
                        { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                        { "optionId": "reject-once", "name": "Reject once", "kind": "reject_once" }
                    ]
                }
            }),
        );
        let resp = read_next_json(lines);
        resp.get("result")
            .and_then(|r| r.get("outcome"))
            .and_then(|o| o.get("optionId"))
            .and_then(Value::as_str)
            .unwrap_or("cancelled")
            .to_string()
    }

    fn read_next_json<R: BufRead>(lines: &mut io::Lines<R>) -> Value {
        for line in lines.map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                return v;
            }
        }
        Value::Null
    }

    fn send_update(stdout: &mut io::Stdout, update: &Value) {
        send(
            stdout,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-fake-1",
                    "update": update
                }
            }),
        );
    }

    fn send(stdout: &mut io::Stdout, val: &Value) {
        let encoded = serde_json::to_string(val).expect("serialize json");
        let _ = writeln!(stdout, "{encoded}");
        let _ = stdout.flush();
    }
}
