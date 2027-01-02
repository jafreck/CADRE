#![cfg(target_os = "linux")]
use cadre_runtime::execution::{
    Agent, AgentOutput, Launch, OutputRequest, Policy, Sandbox, Status,
};
use serde_json::json;
use std::fs;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;

fn fixture(dir: &tempfile::TempDir) -> std::sync::Arc<Sandbox> {
    Sandbox::new(Policy {
        root: dir.path().into(),
        writable: true,
        tool: Some(std::fs::canonicalize("tests/acp_peer.py").unwrap()),
        ..Policy::default()
    })
    .unwrap()
}

#[tokio::test]
async fn usage_protocol_errors_and_permissions_never_relaunch() {
    for (mode, error) in [
        ("deltas", None),
        ("totals", None),
        ("version", Some("VERSION_MISMATCH")),
        ("missing", Some("MISSING_CAPABILITY")),
        ("malformed", Some("MALFORMED")),
        ("limit", Some("RATE_LIMITED")),
        ("permission", None),
        ("read-only", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = Launch::new("/tool", [mode]);
        launch.writable = Some(mode != "read-only");
        let agent = Agent {
            prompt: "hello".into(),
            output: matches!(mode, "deltas" | "totals")
                .then_some(OutputRequest::Text { max_bytes: 8 }),
            require: vec![
                if mode == "missing" {
                    "absent"
                } else {
                    "loadSession"
                }
                .into(),
            ],
            allow: vec!["read".into(), "edit".into(), "execute".into()],
            deny: vec!["execute".into()],
            ..Default::default()
        };
        let execution = fixture(&dir).agent(launch, agent, None).await.unwrap();
        let result = execution.report.agent.unwrap();
        assert_eq!(result.error_code, error, "{mode}: {:?}", execution.stderr);
        if mode != "read-only" {
            let lines = fs::read_to_string(dir.path().join("log")).unwrap();
            assert_eq!(lines.matches("launch").count(), 1);
            assert_eq!(
                lines.contains("new"),
                !matches!(mode, "version" | "missing")
            );
        }
        match mode {
            "deltas" | "totals" => {
                assert_eq!(result.usage.input_tokens, Some(150));
                assert_eq!(result.usage.output_tokens, None);
                assert_eq!(result.usage.cost.is_some(), mode == "totals");
                assert!(matches!(result.output, Some(AgentOutput::Text(text)) if text=="beginend"));
            }
            "permission" => assert!(
                fs::read_to_string(dir.path().join("log"))
                    .unwrap()
                    .ends_with("read:allow_once\nedit:allow_once\nexecute:reject_once\n")
            ),
            "read-only" => assert_eq!(execution.report.status, Status::Completed),
            "limit" => assert_eq!(result.retry_after_ms, Some(1500)),
            _ => {}
        }
    }
}

#[tokio::test]
async fn only_one_complete_validated_final_message_can_succeed() {
    for (mode, error) in [
        ("large-frame", None),
        ("nullable", None),
        ("unsupported", Some("UNSUPPORTED_RESULT")),
        ("missing-result", Some("MISSING_RESULT")),
        ("duplicate", Some("AMBIGUOUS_RESULT")),
        ("unidentified", Some("AMBIGUOUS_RESULT")),
        ("bad-json", Some("INVALID_JSON")),
        ("invalid", Some("INVALID_RESULT")),
        ("oversize", Some("RESULT_TOO_LARGE")),
        ("refusal", Some("INCOMPLETE_TURN")),
        ("max_tokens", Some("INCOMPLETE_TURN")),
        ("schema", Some("UNSUPPORTED_SCHEMA")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let schema = if mode == "schema" {
            json!({"$ref":"https://invalid.example/test"})
        } else {
            json!({"type":["object","null"], "required":["edit"], "properties":{"edit":{"type":"string"}}})
        };
        let agent = serde_json::from_value(json!({"prompt":"plan","output":{
            "mode":"json","maxBytes":if mode=="oversize" { 10 } else { 150000 }, "schema":schema
        }}))
        .unwrap();
        let execution = fixture(&dir)
            .agent(Launch::new("/tool", [mode]), agent, None)
            .await
            .unwrap();
        let outcome = execution.report.agent.unwrap();
        assert_eq!(outcome.error_code, error, "{mode}");
        assert_eq!(outcome.launched, mode != "schema");
        if !outcome.launched {
            assert!(!dir.path().join("log").exists());
            continue;
        }
        let trace = fs::read_to_string(dir.path().join("log")).unwrap();
        assert_eq!(trace.matches("launch").count(), 1);
        if mode == "unsupported" {
            assert!(!trace.contains("new"));
            continue;
        }
        assert_eq!(outcome.usage.total_tokens, Some(12));
        if error.is_some() {
            assert!(outcome.output.is_none());
            assert_eq!(execution.report.status, Status::Failed);
        } else {
            let Some(AgentOutput::Json(value)) = outcome.output else {
                panic!("missing {mode}")
            };
            if mode == "nullable" {
                assert!(value.is_null());
            } else {
                assert_eq!(value["details"], "x".repeat(100000));
            }
        }
    }
}

#[tokio::test]
async fn cancelling_during_namespace_setup_does_not_leave_open_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = fixture(&dir);
    for _ in 0..8 {
        let (stop, signal) = oneshot::channel();
        let launch = Launch::new("/usr/bin/sleep", ["30"]);
        let job = sandbox.exec(launch, Some(signal));
        tokio::pin!(job);
        // Poll the launch once, then cancel before waiting for any child output.
        tokio::select! {
            biased;
            _ = &mut job => panic!("unexpected early exit"),
            () = std::future::ready(()) => stop.send(()).unwrap(),
        }
        let result = timeout(Duration::from_secs(5), job).await.unwrap().unwrap();
        assert_eq!(result.report.status, Status::Cancelled);
    }
}

#[tokio::test]
async fn cancellation_reaps_detached_descendants_even_under_pressure() {
    for mode in ["cooperate", "ignore", "flood"] {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = fixture(&dir);
        let (stop, cancel) = oneshot::channel();
        let task = tokio::spawn(async move {
            sandbox
                .agent(Launch::new("/tool", [mode]), Agent::default(), Some(cancel))
                .await
        });
        timeout(Duration::from_secs(5), async {
            while !dir.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let lock = fs::File::open(dir.path().join("alive")).unwrap();
        assert!(lock.try_lock().is_err());
        stop.send(()).unwrap();
        let result = timeout(Duration::from_secs(4), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result.report.status, Status::Cancelled);
        lock.try_lock()
            .expect("namespace still has a living descendant");
        if mode == "cooperate" {
            assert!(
                fs::read_to_string(dir.path().join("log"))
                    .unwrap()
                    .contains("cancel")
            );
        }
    }
}

#[tokio::test]
async fn native_driver_enforces_mounts_network_environment_and_independent_output_limits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join(".git"), "protected").unwrap();
    let sandbox = Sandbox::new(Policy {
        root: root.into(),
        writable: true,
        ..Default::default()
    })
    .unwrap();
    let proof = sandbox.verify().await.unwrap();
    assert_eq!(proof.status, Status::Completed, "{proof:?}");
    let checks = proof.proof.unwrap();
    assert!(checks.network_denied && checks.protected_write_denied && checks.workspace_writable);
    let launch = Launch::new(
        "/usr/bin/python3",
        [
            "-I",
            "-c",
            r#"
import os, pathlib, sys
assert os.getcwd() == '/work' and os.environ['HOME'] == '/home'
assert not os.path.exists('/etc/passwd')
assert pathlib.Path('.git').read_text() == 'protected'
try: open('.git', 'a')
except PermissionError: pass
except OSError as e: assert e.errno == 30
else: raise AssertionError('writable Git metadata')
pathlib.Path('allowed').write_text('ok')
sys.stdout.buffer.write(b'x' * 200000)
sys.stderr.buffer.write(b'err\x00')
"#,
        ],
    );
    let result = sandbox.exec(launch, None).await.unwrap();
    assert_eq!(result.report.status, Status::Completed, "{result:?}");
    assert_eq!(fs::read(root.join("allowed")).unwrap(), b"ok");
    assert_eq!(result.stdout, vec![b'x'; 65536]);
    assert!(result.report.stdout_truncated && !result.report.stderr_truncated);
    assert_eq!(result.stderr, b"err\0");
}

#[tokio::test]
async fn construction_and_wire_policy_cannot_widen_the_grant() {
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/", dir.path().join("link")).unwrap();
    let sandbox = Sandbox::new(Policy {
        root: dir.path().into(),
        ..Default::default()
    })
    .unwrap();
    let mut launch = Launch::new("/usr/bin/true", [] as [&str; 0]);
    launch.writable = Some(true);
    assert!(sandbox.exec(launch, None).await.is_err());
    for opts in [
        json!({"network":true}),
        json!({"directory":"../"}),
        json!({"directory":"link"}),
        json!({"directory":".git"}),
    ] {
        let mut request = opts;
        request["program"] = json!("/usr/bin/true");
        assert!(
            sandbox
                .exec(serde_json::from_value(request).unwrap(), None)
                .await
                .is_err()
        );
    }
    let proof = sandbox.verify().await.unwrap();
    assert!(!proof.proof.unwrap().workspace_writable);
}
