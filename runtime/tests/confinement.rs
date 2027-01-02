#![cfg(target_os = "linux")]
use cadre_runtime::execution::{
    Agent, AgentOutput, Execution, Launch, OutputRequest, Policy, Sandbox, Service, Status,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;

fn fixture(dir: &tempfile::TempDir) -> std::sync::Arc<Sandbox> {
    Sandbox::new(Policy {
        root: dir.path().into(),
        writable: true,
        tool: Some(std::fs::canonicalize("../tests/fixtures/acp_peer.py").unwrap()),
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
        assert_eq!(
            execution.report.status == Status::Completed,
            error.is_none()
        );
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
        ("agy", None),
        ("unknown-agy", Some("UNSUPPORTED_RESULT")),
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
        if error == Some("UNSUPPORTED_RESULT") {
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
async fn interruption_at_the_namespace_gate_never_runs_user_code() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = fixture(&dir);
    for agent in [true, false] {
        for status in [Status::Cancelled, Status::TimedOut] {
            let (stop, signal) = oneshot::channel();
            let mut launch = Launch::new("/usr/bin/touch", ["ran"]);
            if status == Status::TimedOut {
                launch.timeout_ms = Some(50);
            }
            let job = async {
                if agent {
                    sandbox.agent(launch, Agent::default(), Some(signal)).await
                } else {
                    sandbox.exec(launch, Some(signal)).await
                }
            };
            tokio::pin!(job);
            // No recorder or services: the first await is the namespace handshake.
            tokio::select! {
                biased;
                _ = &mut job => panic!("unexpected early exit"),
                () = std::future::ready(()) => {}
            }
            if status == Status::Cancelled {
                stop.send(()).unwrap();
            } else {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            let result = timeout(Duration::from_secs(5), job).await.unwrap().unwrap();
            assert_eq!(result.report.status, status);
            assert_eq!(result.report.exit_code, None);
            if agent {
                assert!(!result.report.agent.unwrap().launched);
            }
            assert!(!dir.path().join("ran").exists());
        }
    }
}

#[tokio::test]
async fn only_inbound_session_activity_refreshes_silence_not_the_total_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = fixture(&dir);
    for (mode, total, expected, code) in [
        (
            "metered",
            5000,
            Status::TimedOut,
            Some("INACTIVITY_TIMEOUT"),
        ),
        ("noise", 5000, Status::TimedOut, Some("INACTIVITY_TIMEOUT")),
        ("active", 5000, Status::Completed, None),
        ("active", 550, Status::TimedOut, None),
    ] {
        let mut launch = Launch::new("/tool", [mode]);
        launch.timeout_ms = Some(total);
        let options = Agent {
            inactivity_ms: Some(350),
            ..Agent::default()
        };
        let result = sandbox.agent(launch, options, None).await.unwrap();
        assert_eq!(result.report.status, expected, "{mode}");
        let agent = result.report.agent.unwrap();
        assert_eq!(agent.error_code, code, "{mode}");
        if mode == "metered" {
            assert_eq!(agent.usage.total_tokens, Some(12));
            assert!(
                fs::read_to_string(dir.path().join("log"))
                    .unwrap()
                    .contains("cancel")
            );
        }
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

#[tokio::test]
async fn named_executables_select_only_their_own_environment() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path().join("work");
    fs::create_dir(&root).unwrap();
    let mut policy = Policy {
        root,
        ..Default::default()
    };
    for name in ["first", "second"] {
        let executable = dir.path().join(name);
        fs::write(
            &executable,
            format!("#!/usr/bin/sh\nprintf '{name}:%s:%s' \"$FIRST\" \"$SECOND\"\n"),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        policy.tools.insert(
            name.into(),
            cadre_runtime::execution::Tool {
                executable,
                environment: [(name.to_uppercase(), name.to_owned())].into(),
            },
        );
    }
    let sandbox = Sandbox::new(policy.clone()).unwrap();
    let launch = |name| Launch::tool(name, [] as [&str; 0]);
    let (first, second) = tokio::try_join!(
        sandbox.exec(launch("first"), None),
        sandbox.exec(launch("second"), None),
    )
    .unwrap();
    assert_eq!(first.stdout, b"first:first:");
    assert_eq!(second.stdout, b"second::second");
    let env = sandbox
        .exec(Launch::new("/usr/bin/env", [] as [&str; 0]), None)
        .await
        .unwrap();
    let text = String::from_utf8(env.stdout).unwrap();
    assert!(!text.contains("FIRST=") && !text.contains("SECOND="));
    for program in ["/tool", "/tool/missing", "/tool/../first"] {
        assert!(sandbox.resolve(&Launch::new(program, ["arg"])).is_err());
    }
    policy.environment.insert("COMMON".into(), "no".into());
    assert!(Sandbox::new(policy.clone()).is_err());
    policy.environment.clear();
    policy
        .tools
        .get_mut("first")
        .unwrap()
        .environment
        .insert("HOME".into(), "bad".into());
    assert!(Sandbox::new(policy).is_err());
}

#[tokio::test]
async fn selected_inputs_and_toolchains_are_pinned_read_only_and_not_inherited() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let base = dir.path();
    for path in ["work", "source", "compiler/bin", "unused/bin"] {
        fs::create_dir_all(base.join(path)).unwrap();
    }
    fs::write(base.join("source/text"), "source").unwrap();
    fs::write(base.join("brief"), "attachment").unwrap();
    fs::write(base.join("private"), "not selected").unwrap();
    let program = base.join("compiler/bin/show");
    fs::write(
        &program,
        r#"#!/usr/bin/sh
set -e
test "$PATH" = /tools/compiler/bin:/usr/bin:/bin
test ! -e /tools/unused
test ! -e /inputs/private
for file in /inputs/source/text /inputs/brief.txt "$0"; do
    if (echo bad >> "$file") 2>/dev/null; then exit 1; fi
done
cat /inputs/source/text /inputs/brief.txt
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("show", base.join("compiler/bin/alias")).unwrap();
    fs::write(base.join("compiler/bin/plain"), "not executable").unwrap();
    let sandbox = Sandbox::new(
        serde_json::from_value(json!({
            "root": base.join("work"),
            "inputs": {"source":base.join("source"), "brief.txt":base.join("brief"),
                "private":base.join("private")},
            "toolchains": {"compiler":base.join("compiler"), "unused":base.join("unused")}
        }))
        .unwrap(),
    )
    .unwrap();
    for name in ["compiler", "source", "brief"] {
        fs::rename(base.join(name), base.join(format!("{name}.old"))).unwrap();
        symlink("private", base.join(name)).unwrap();
    }
    let mut launch: Launch = serde_json::from_value(json!({
        "program":"/tools/compiler/bin/show", "inputs":["source", "brief.txt"],
        "toolchains":["compiler"], "timeoutMs":900000
    }))
    .unwrap();
    let result = sandbox.exec(launch.clone(), None).await.unwrap();
    assert_eq!(result.report.status, Status::Completed, "{result:?}");
    assert_eq!(result.stdout, b"sourceattachment");
    let effective = result.report.effective;
    assert_eq!(effective.inputs, launch.inputs);
    assert_eq!(effective.toolchains, launch.toolchains);
    assert_eq!(effective.timeout_ms, 900_000);
    for file in ["alias", "plain", "../bin/show", "/show"] {
        launch.program = format!("/tools/compiler/bin/{file}");
        assert!(sandbox.resolve(&launch).is_err(), "{file}");
    }
    launch.program = "/tools/compiler/bin/show".into();
    launch.toolchains.clear();
    assert!(sandbox.resolve(&launch).is_err());

    let ordinary = Launch::new(
        "/usr/bin/sh",
        [
            "-ec",
            "test ! -e /inputs; test ! -e /tools; test \"$PATH\" = /usr/bin:/bin",
        ],
    );
    let result = sandbox.exec(ordinary, None).await.unwrap();
    assert_eq!(result.report.status, Status::Completed, "{result:?}");
    assert_eq!(fs::read(base.join("private")).unwrap(), b"not selected");
}

#[tokio::test]
async fn scratch_shares_build_outputs_only_inside_one_offline_command() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(root.join(".git/HEAD"), "protected").unwrap();
    fs::write(root.join(".source file"), "candidate").unwrap();
    symlink(".source file", root.join("source")).unwrap();
    let sandbox = Sandbox::new(Policy {
        root: root.into(),
        writable: true,
        network: true,
        ..Default::default()
    })
    .unwrap();
    let mut launch = Launch::new(
        "/usr/bin/sh",
        [
            "-ec",
            r#"
test "$1" = '$(touch surprise)'
test "$PWD" = /work && test "$HOME" = /home && test "$TMPDIR" = /tmp
test -L source
test ! -e build
test ! -e "$HOME/cache"
test ! -e "$TMPDIR/cache"
touch "$HOME/cache" "$TMPDIR/cache"
cat source > build
test "$(cat build)" = candidate
echo compiled > source
test "$(cat /candidate/source)" = candidate
test "$(cat .git/HEAD)" = protected
for file in /candidate/source /candidate/.git/HEAD .git/HEAD; do
    if (echo bad >> "$file") 2>/dev/null; then exit 1; fi
done
/usr/bin/python3 -I -c "$2"
"#,
            "build",
            "$(touch surprise)",
            include_str!("../src/probe.py"),
        ],
    );
    launch.scratch = true;
    for _ in 0..2 {
        let result = sandbox.exec(launch.clone(), None).await.unwrap();
        assert_eq!(result.report.status, Status::Completed, "{result:?}");
        let effective = result.report.effective;
        assert!(effective.scratch && !effective.writable && !effective.network);
        let proof: cadre_runtime::execution::Proof =
            serde_json::from_slice(&result.stdout).unwrap();
        assert!(proof.workspace_writable && proof.network_denied);
    }
    assert_eq!(fs::read(root.join("source")).unwrap(), b"candidate");
    assert_eq!(fs::read(root.join(".git/HEAD")).unwrap(), b"protected");
    assert!(!root.join("build").exists() && !root.join("surprise").exists());
    launch.writable = Some(true);
    assert!(sandbox.resolve(&launch).is_err());
    launch.writable = None;
    launch.network = Some(true);
    assert!(sandbox.resolve(&launch).is_err());
}

#[test]
fn grants_reject_unsafe_paths_and_private_log_aliases() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let base = dir.path();
    for path in [
        "work",
        "private",
        "private/command",
        "compiler",
        "valid",
        "valid/bin",
    ] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(base.join(path))
            .unwrap();
    }
    fs::write(base.join("private/secret"), "sensitive").unwrap();
    fs::write(base.join("private/command/tool"), "tool").unwrap();
    fs::hard_link(base.join("private/secret"), base.join("alias")).unwrap();
    symlink("private", base.join("link")).unwrap();
    symlink("/usr/bin", base.join("compiler/bin")).unwrap();
    for mut policy in [
        json!({"inputs":{"../escape":base.join("private")}}),
        json!({"toolchains":{"a:b":base.join("valid")}}),
        json!({"toolchains":{"unsafe":base.join("compiler")}}),
        json!({"inputs":{"system":"/etc/passwd"}}),
        json!({"inputs":{"link":base.join("link")}}),
        json!({"commandDirectory":base.join("work")}),
        json!({"commandDirectory":base.join("private"),"inputs":{"log":base.join("private/secret")}}),
        json!({"transcriptDirectory":base.join("private"),"inputs":{"alias":base.join("alias")}}),
        json!({"transcriptDirectory":base.join("private"),"commandDirectory":base.join("private/command")}),
        json!({"commandDirectory":base.join("private/command"), "tool":base.join("private/command/tool")}),
    ] {
        policy["root"] = json!(base.join("work"));
        assert!(
            Sandbox::new(serde_json::from_value(policy.clone()).unwrap()).is_err(),
            "{policy}"
        );
    }
    fs::set_permissions(base.join("private"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        Sandbox::new(Policy {
            root: base.join("work"),
            command_directory: Some(base.join("private")),
            ..Default::default()
        })
        .is_err()
    );
}

fn recording_fixture(dir: &tempfile::TempDir) -> std::sync::Arc<Sandbox> {
    let root = dir.path().join("work");
    let logs = dir.path().join("logs");
    let transcripts = dir.path().join("transcripts");
    fs::create_dir(&root).unwrap();
    for path in [&logs, &transcripts] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    Sandbox::new(Policy {
        root,
        writable: true,
        command_directory: Some(logs),
        transcript_directory: Some(transcripts),
        tool: Some(fs::canonicalize("../tests/fixtures/acp_peer.py").unwrap()),
        ..Default::default()
    })
    .unwrap()
}

async fn lose_partial(
    job: impl Future<Output = std::io::Result<Execution>>,
    path: std::path::PathBuf,
) -> Execution {
    tokio::pin!(job);
    // Start the writer, then hold the launch future until its open file is
    // unlinked. Writes can succeed but sync_close must reject publication.
    tokio::select! {
        biased;
        _ = &mut job => panic!("unexpected early exit"),
        () = std::future::ready(()) => {}
    }
    timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fs::remove_file(path).unwrap();
        job.await.unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn failed_log_finalization_keeps_the_command_exit_and_previews() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let logs = dir.path().join("logs");
    let sandbox = recording_fixture(&dir);
    for code in [0, 7] {
        let mut launch = Launch::new(
            "/usr/bin/sh",
            ["-ec", &format!("echo out; echo err >&2; exit {code}")],
        );
        let id = format!("build{code}");
        launch.log = Some(id.clone());
        let result = lose_partial(
            sandbox.exec(launch, None),
            logs.join(format!("{id}.partial/stdout")),
        )
        .await;
        assert_eq!(result.report.status, Status::Failed);
        assert_eq!(result.report.exit_code, Some(code));
        assert_eq!(result.stdout, b"out\n");
        assert_eq!(result.stderr, b"err\n");
        let [issue] = &result.report.settlement_errors[..] else {
            panic!("expected just the failed recording: {:?}", result.report);
        };
        assert_eq!(issue.stage, "finishRecording");
        assert_eq!(issue.kind, "NotFound");
        let log = result.report.log.unwrap();
        assert_eq!(log.id, id);
        assert!(!log.complete && !logs.join(format!("{id}.command")).exists());
    }
}

#[tokio::test]
async fn failed_transcript_keeps_usage_stop_and_protocol_failure() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let logs = dir.path().join("transcripts");
    let sandbox = recording_fixture(&dir);
    for (mode, reason, tokens, error) in [
        ("totals", "end_turn", 150, "RECORDING_FAILED"),
        ("refusal", "refusal", 12, "INCOMPLETE_TURN"),
    ] {
        let agent = Agent {
            transcript: Some(mode.into()),
            ..Default::default()
        };
        let result = lose_partial(
            sandbox.agent(Launch::new("/tool", [mode]), agent, None),
            logs.join(format!("{mode}.partial")),
        )
        .await;
        assert_eq!(result.report.status, Status::Failed);
        let report = result.report.agent.unwrap();
        assert!(report.launched && report.recording_error && !report.cleanup_error);
        assert_eq!(report.error_code, Some(error));
        assert_eq!(report.stop_reason.as_deref(), Some(reason));
        assert_eq!(report.usage.total_tokens, Some(tokens));
        assert!(!report.transcript.unwrap().complete);
        assert!(!logs.join(format!("{mode}.transcript")).exists());
    }
    let trace = fs::read_to_string(dir.path().join("work/log")).unwrap();
    assert_eq!(trace.matches("launch").count(), 2);
}

#[tokio::test]
async fn only_selected_finalized_command_streams_reach_a_repair() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path().join("work");
    let logs = dir.path().join("logs");
    let sandbox = recording_fixture(&dir);
    let mut record = Launch::new(
        "/usr/bin/sh",
        [
            "-ec",
            "echo out; head -c 70000 /dev/zero >&2; printf last >&2",
        ],
    );
    record.log = Some("build_1".into());
    let result = sandbox.exec(record, None).await.unwrap();
    assert!(result.report.stderr_truncated && result.report.log.unwrap().complete);
    let pinned = dir.path().join("original");
    fs::rename(&logs, &pinned).unwrap();
    fs::create_dir(&logs).unwrap();
    fs::write(pinned.join("build_1.command/other"), "private").unwrap();
    fs::create_dir(pinned.join("other.command")).unwrap();
    symlink(
        "../build_1.command/stdout",
        pinned.join("other.command/stdout"),
    )
    .unwrap();
    fs::write(pinned.join("other.command/stderr"), "secret").unwrap();
    fs::create_dir(pinned.join("unfinished.partial")).unwrap();
    for stream in ["stdout", "stderr"] {
        fs::write(pinned.join("unfinished.partial").join(stream), "partial").unwrap();
    }
    let mut repair = Launch::new(
        "/usr/bin/sh",
        [
            "-ec",
            r#"
test "$(cat /evidence/build_1/stdout)" = out
test "$(tail -c4 /evidence/build_1/stderr)" = last
test ! -e /evidence/build_1/other
test ! -e /evidence/other
test ! -e /evidence/other.command
test ! -e /evidence/unfinished.partial
if (echo bad >> /evidence/build_1/stderr) 2>/dev/null; then exit 1; fi
"#,
        ],
    );
    repair.evidence.push("build_1".into());
    let result = sandbox.exec(repair, None).await.unwrap();
    assert_eq!(result.report.status, Status::Completed, "{result:?}");
    assert_eq!(result.report.effective.evidence, ["build_1"]);
    for opts in [
        json!({"evidence":["other"]}),
        json!({"evidence":["unfinished"], "log":"denied"}),
        json!({"evidence":["../build_1"]}),
        json!({"evidence":["build_1","build_1"]}),
        json!({"inputs":["missing"]}),
        json!({"toolchains":["missing"]}),
        json!({"timeoutMs":3_600_001}),
    ] {
        let mut request = opts;
        request["program"] = json!("/usr/bin/touch");
        request["args"] = json!(["ran"]);
        assert!(
            sandbox
                .exec(serde_json::from_value(request).unwrap(), None)
                .await
                .is_err()
        );
    }
    for scratch in [false, true] {
        let mut agent = Launch::new("/tool", ["audit"]);
        agent.scratch = scratch;
        agent.log = (!scratch).then(|| "agent".into());
        let result = sandbox.agent(agent, Agent::default(), None).await.unwrap();
        assert!(!result.report.agent.unwrap().launched);
    }
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    assert!(!pinned.join("agent.partial").exists());
    assert!(!pinned.join("denied.partial").exists());
}

#[tokio::test]
async fn services_require_explicit_offline_command_grants() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let program = "/usr/bin/true";
    let grant = json!({"program":program});
    let policy = |services| json!({"root":dir.path(),"services":services});
    for name in ["../bad", "/root", "host:123", "."] {
        assert!(
            Sandbox::new(serde_json::from_value(policy(json!({name:&grant}))).unwrap()).is_err()
        );
    }
    assert!(
        serde_json::from_value::<Policy>(policy(json!({
            "a":{"program":program,"loopback":123}
        })))
        .is_err()
    );
    let mut grants: Policy = serde_json::from_value(policy(json!({
        "a":grant, "b":grant, "c":grant, "d":grant,
        "bad":{"program":"/work/untrusted"}
    })))
    .unwrap();
    grants.writable = true;
    grants.network = true;
    let sandbox = Sandbox::new(grants).unwrap();
    let mut check = Launch::new(program, [] as [&str; 0]);
    check.services.push("a".into());
    assert!(sandbox.resolve(&check).is_err());
    check.network = Some(false);
    assert!(sandbox.resolve(&check).is_err());
    check.writable = Some(false);
    check.network = Some(true);
    assert!(sandbox.resolve(&check).is_err());
    check.network = Some(false);
    let agent = sandbox
        .agent(check.clone(), Agent::default(), None)
        .await
        .unwrap();
    assert!(!agent.report.agent.unwrap().launched);
    for names in [
        vec!["a", "missing"],
        vec!["a", "bad"],
        vec!["a", "a"],
        vec!["a", "b", "c", "d"],
    ] {
        check.services = names.into_iter().map(String::from).collect();
        assert!(sandbox.resolve(&check).is_err());
    }
}

const DETACH: &str = r#"
import fcntl, os, signal

def detach(name):
    # The test observes the lock; the parent waits for the pipe before READY.
    reader, writer = os.pipe()
    if os.fork() == 0:
        os.close(reader)
        os.setsid()
        lock = open(name, 'rb')
        fcntl.flock(lock, fcntl.LOCK_EX)
        os.write(writer, b'1')
        os.close(writer)
        signal.pause()
        os._exit(0)
    os.close(writer)
    assert os.read(reader, 1) == b'1'
    os.close(reader)
"#;

const SERVER: &str = r#"
import socket, stat, sys
from pathlib import Path
name, mode = sys.argv[1:]
directory = Path('/services', name)
address = str(directory / 'socket')
assert os.listdir('/services') == [name]
assert stat.S_IMODE(directory.stat().st_mode) == 0o700
assert os.statvfs('/work').f_flag & os.ST_RDONLY
assert not Path('/inputs').exists()
assert not Path('/candidate').exists()
assert not Path('/proc/net/route').read_text().splitlines()[1:]
detach(name)
if mode == 'stall':
    signal.pause()
if mode == 'exit':
    sys.exit(1)
server = socket.socket(socket.AF_UNIX)
if mode == 'file':
    Path(address).touch()
else:
    server.bind(address)
    if mode != 'bound':
        server.listen()
sys.stderr.buffer.write(b'e' * 200000)
print('READY!' if mode == 'wrong' else 'READY', flush=True)
sys.stdout.buffer.write(b'o' * 200000)
sys.stdout.flush()
if mode != 'serve':
    signal.pause()
client, _ = server.accept()
if client.recv(16) == b'exit':
    sys.exit(0)
client.sendall(' '.join(os.readlink('/proc/self/ns/' + ns) for ns in ('net','pid','mnt')).encode())
signal.pause()
"#;

fn services_fixture(dir: &tempfile::TempDir, mode: &str) -> std::sync::Arc<Sandbox> {
    let root = dir.path().join("work");
    let logs = dir.path().join("logs");
    fs::create_dir(&root).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&logs).unwrap();
    for lock in ["a", "b", "c", "check"] {
        fs::File::create(root.join(lock)).unwrap();
    }
    let server = format!("{DETACH}{SERVER}");
    let services = [("a", "serve"), ("b", mode), ("c", "serve")]
        .into_iter()
        .map(|(name, mode)| {
            (
                name.into(),
                Service {
                    program: "/usr/bin/python3".into(),
                    args: ["-I", "-c", server.as_str(), name, mode]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                },
            )
        })
        .collect();
    Sandbox::new(Policy {
        root,
        command_directory: Some(logs),
        services,
        ..Default::default()
    })
    .unwrap()
}

fn service_check(code: &str) -> Launch {
    let mut check = Launch::new("/usr/bin/python3", ["-I", "-c", code]);
    check.services = vec!["a".into(), "b".into()];
    check.timeout_ms = Some(5_000);
    check
}

fn assert_released(dir: &tempfile::TempDir) {
    for name in ["a", "b", "c", "check"] {
        fs::File::open(dir.path().join("work").join(name))
            .unwrap()
            .try_lock()
            .unwrap_or_else(|_| panic!("live {name} descendant"));
    }
}

#[tokio::test]
async fn selected_services_are_private_offline_and_separate_from_check_logs() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let sandbox = services_fixture(&dir, "serve");
    let mut check = service_check(
        r#"
import os, socket
from pathlib import Path
assert sorted(os.listdir('/services')) == ['a', 'b']
seen = set(os.readlink('/proc/self/ns/' + ns) for ns in ('net', 'pid', 'mnt'))
for name in ('a', 'b'):
    directory = Path('/services', name)
    assert os.statvfs(directory).f_flag & os.ST_RDONLY
    with socket.socket(socket.AF_UNIX) as client:
        client.connect(str(directory / 'socket'))
        client.sendall(b'ping')
        seen.update(client.recv(256).decode().split())
assert len(seen) == 9
Path('build').touch()
print('verified')
"#,
    );
    check.scratch = true;
    check.log = Some("verify".into());
    let result = sandbox.exec(check, None).await.unwrap();
    assert_eq!(result.report.status, Status::Completed, "{result:?}");
    assert_eq!(result.report.effective.services, ["a", "b"]);
    assert_eq!(result.report.service_error, None);
    assert!(result.report.log.unwrap().complete);
    assert_eq!(result.stdout, b"verified\n");
    assert!(result.stderr.is_empty());
    let log = dir.path().join("logs/verify.command");
    assert_eq!(fs::read(log.join("stdout")).unwrap(), result.stdout);
    assert_eq!(fs::read(log.join("stderr")).unwrap(), result.stderr);
    assert!(!dir.path().join("work/build").exists());
    assert_released(&dir);
}

#[tokio::test]
async fn services_must_listen_and_send_the_exact_marker_before_the_check_starts() {
    for mode in ["file", "bound", "wrong", "exit", "stall"] {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let sandbox = services_fixture(&dir, mode);
        let mut check = service_check("print('unexpected')");
        if mode == "stall" {
            check.timeout_ms = Some(500);
        }
        let result = sandbox.exec(check, None).await.unwrap();
        let status = if mode == "stall" {
            Status::TimedOut
        } else {
            Status::Failed
        };
        assert_eq!(result.report.status, status, "{mode}: {result:?}");
        assert_eq!(result.report.service_error, Some("SERVICE_START_FAILED"));
        assert_eq!(result.report.exit_code, None);
        assert!(result.stdout.is_empty() && result.stderr.is_empty());
        assert_released(&dir);
    }
}

#[tokio::test]
async fn service_exit_timeout_and_cancellation_reap_all_groups_including_during_readiness() {
    for mode in ["exit", "cancel", "stall", "timeout"] {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let sandbox = services_fixture(&dir, if mode == "stall" { mode } else { "serve" });
        let mut check = service_check(&format!(
            r#"{DETACH}
import socket, sys
detach('check')
client = socket.socket(socket.AF_UNIX)
client.connect('/services/b/socket')
print('running', flush=True)
client.sendall(sys.argv[1].encode())
signal.pause()
"#,
        ));
        check.args.push(mode.into());
        check.services.push("c".into());
        if mode == "timeout" {
            check.timeout_ms = Some(2_000);
        }
        check.log = Some("check".into());
        let (stop, signal) = oneshot::channel();
        let task = tokio::spawn(async move { sandbox.exec(check, Some(signal)).await });
        if matches!(mode, "cancel" | "stall") {
            let name = if mode == "stall" { "b" } else { "check" };
            let lock = fs::File::open(dir.path().join("work").join(name)).unwrap();
            timeout(Duration::from_secs(4), async {
                while lock.try_lock().is_ok() {
                    lock.unlock().unwrap();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            stop.send(()).unwrap();
        }
        let result = timeout(Duration::from_secs(4), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let (status, error) = match mode {
            "exit" => (Status::Failed, Some("SERVICE_EXITED")),
            "timeout" => (Status::TimedOut, None),
            _ => (Status::Cancelled, None),
        };
        assert_eq!(result.report.status, status, "{result:?}");
        assert_eq!(result.report.service_error, error);
        if status != Status::Cancelled {
            assert!(result.report.log.unwrap().complete);
            assert_eq!(result.stdout, b"running\n");
        }
        assert_released(&dir);
    }
}
