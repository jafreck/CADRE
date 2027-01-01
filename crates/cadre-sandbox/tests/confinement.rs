use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cadre_sandbox::{
    DockerConfig, DriverKind, EnvPolicy, ExecRequest, FsPolicy, NetworkMode, Sandbox,
    SandboxConfig, SandboxError, SandboxMode, ScratchFile, SpawnRequest, TimeoutAxis,
    TimeoutPolicy, VerifyResult, canonicalize_existing, remove_tree_force,
};
use schemars::schema_for;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let raw = std::env::temp_dir().join(format!("cadre-it-{name}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&raw).expect("create test temp dir");
        let path = canonicalize_existing(&raw).expect("canonicalize test temp dir");
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = remove_tree_force(&self.path);
    }
}

fn require_confinement() -> bool {
    std::env::var("CADRE_REQUIRE_CONFINEMENT")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn make_confined_sandbox(base: &TestDir, fs_policy: FsPolicy) -> Option<Sandbox> {
    let config = SandboxConfig {
        mode: SandboxMode::Auto,
        fs_policy,
        scratch_base_dir: base.path.join("scratch"),
        ..SandboxConfig::default()
    };
    match Sandbox::new(config) {
        Ok(sb) => {
            assert_ne!(sb.driver(), DriverKind::Disabled);
            Some(sb)
        }
        Err(err) => {
            assert!(
                !require_confinement(),
                "CADRE_REQUIRE_CONFINEMENT=1 is set but confinement driver failed: {err}"
            );
            eprintln!("skipping confinement test (driver unavailable): {err}");
            None
        }
    }
}

#[tokio::test]
async fn verify_succeeds_under_real_os_confinement() {
    let base = TestDir::new("verify");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    let result = sandbox.verify().await.expect("verify failed");
    assert!(result.confined, "expected confined=true: {result:?}");
    assert!(
        result.shell_available,
        "expected shell_available=true: {result:?}"
    );
    assert!(result.passed, "expected verify.passed=true: {result:?}");
}

#[tokio::test]
async fn verify_succeeds_even_when_temp_dir_is_in_write_roots() {
    let base = TestDir::new("verify-temp-rw");
    let Some(sandbox) = make_confined_sandbox(
        &base,
        FsPolicy {
            read_roots: vec![],
            write_roots: vec![std::env::temp_dir()],
            deny_write_roots: vec![],
        },
    ) else {
        return;
    };

    let result = sandbox.verify().await.expect("verify failed");
    assert!(result.confined, "expected confined=true: {result:?}");
    assert!(
        result.passed,
        "expected verify.passed=true even with temp_dir in write_roots: {result:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn verify_succeeds_under_confinement_with_clean_empty_path() {
    let base = TestDir::new("verify-empty-path");
    let Some(base_sb) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    let sandbox = base_sb
        .derive(|cfg| {
            cfg.env = EnvPolicy::Clean {
                pass_through: vec![],
                set: BTreeMap::from([("PATH".to_string(), String::new())]),
            };
        })
        .expect("derive empty-PATH sandbox");

    let result = sandbox.verify().await.expect("verify failed");
    assert!(result.confined, "expected confined=true: {result:?}");
    assert!(result.shell_available, "checks={:?}", result.checks);
    assert!(
        result.passed,
        "expected verify.passed=true with EnvPolicy::Clean and empty PATH: {result:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn scratch_isolation_seeded_files_and_readonly_cleanup() {
    let base = TestDir::new("scratch");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    let req = ExecRequest {
        command: "/bin/sh".to_string(),
        args: vec![
            "-c".to_string(),
            concat!(
                "set -e; ",
                "echo \"HOME=$HOME\"; ",
                "echo \"TMPDIR=$TMPDIR\"; ",
                "echo \"CACHE=$XDG_CACHE_HOME\"; ",
                "echo \"CONFIG=$XDG_CONFIG_HOME\"; ",
                "echo \"DATA=$XDG_DATA_HOME\"; ",
                "cat \"$XDG_CONFIG_HOME/demo/secret.txt\"; ",
                "ls -ld \"$XDG_CONFIG_HOME/demo/secret.txt\"; ",
                "mkdir -p \"$TMPDIR/locked\"; ",
                "printf 'ro' > \"$TMPDIR/locked/file.txt\"; ",
                "chmod 444 \"$TMPDIR/locked/file.txt\"; ",
                "chmod 555 \"$TMPDIR/locked\""
            )
            .to_string(),
        ],
        scratch_files: vec![ScratchFile {
            relative_path: PathBuf::from("config/demo/secret.txt"),
            content: "seeded-secret-value\n".to_string(),
            executable: false,
        }],
        ..ExecRequest::new("")
    };

    let out = sandbox.exec(req).await.expect("exec failed");
    assert_eq!(out.exit_code, Some(0), "stderr={}", out.stderr);
    assert!(out.stdout.contains("seeded-secret-value"));
    assert!(
        out.stdout.contains("-rw-------"),
        "expected 0600 mode on seeded file, got:\n{}",
        out.stdout
    );

    // Scratch root must have been completely cleaned up despite 0444/0555 artifacts.
    let scratch_parent = base.path.join("scratch");
    let remaining: Vec<_> = fs::read_dir(&scratch_parent)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        remaining.is_empty(),
        "scratch invocation directory leaked: {remaining:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn write_roots_allowed_and_outside_writes_blocked() {
    let base = TestDir::new("write-roots");
    let writable = base.path.join("writable");
    let readonly = base.path.join("readonly");
    let unlisted = base.path.join("unlisted");
    fs::create_dir_all(&writable).unwrap();
    fs::create_dir_all(&readonly).unwrap();
    fs::create_dir_all(&unlisted).unwrap();

    let Some(sandbox) = make_confined_sandbox(
        &base,
        FsPolicy {
            read_roots: vec![readonly.clone()],
            write_roots: vec![writable.clone()],
            deny_write_roots: vec![],
        },
    ) else {
        return;
    };

    // Write inside write_root succeeds.
    let ok_path = writable.join("ok.txt");
    let out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("printf 'allowed' > '{}'", ok_path.display()),
            ],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "stderr={}", out.stderr);
    assert_eq!(fs::read_to_string(&ok_path).unwrap(), "allowed");

    // Write inside read_root is blocked.
    let ro_target = readonly.join("nope.txt");
    let out_ro = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("printf 'nope' > '{}'", ro_target.display()),
            ],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_ne!(out_ro.exit_code, Some(0));
    assert!(!ro_target.exists());

    // Write inside unlisted host path is blocked.
    let unlisted_target = unlisted.join("nope.txt");
    let out_unlisted = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("printf 'nope' > '{}'", unlisted_target.display()),
            ],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_ne!(out_unlisted.exit_code, Some(0));
    assert!(!unlisted_target.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn deny_write_root_overrides_enclosing_write_root() {
    let base = TestDir::new("deny-write");
    let workspace = base.path.join("workspace");
    let protected = workspace.join(".git");
    fs::create_dir_all(&protected).unwrap();
    let head_file = protected.join("HEAD");
    fs::write(&head_file, "ref: refs/heads/main\n").unwrap();

    let Some(sandbox) = make_confined_sandbox(
        &base,
        FsPolicy {
            read_roots: vec![],
            write_roots: vec![workspace.clone()],
            deny_write_roots: vec![protected.clone()],
        },
    ) else {
        return;
    };

    // Sibling write in workspace succeeds and reading protected/.git/HEAD succeeds.
    let sibling = workspace.join("code.rs");
    let ok_out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!(
                    "printf 'fn main() {{}}' > '{}' && cat '{}'",
                    sibling.display(),
                    head_file.display()
                ),
            ],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_eq!(ok_out.exit_code, Some(0), "stderr={}", ok_out.stderr);
    assert!(ok_out.stdout.contains("refs/heads/main"));
    assert_eq!(fs::read_to_string(&sibling).unwrap(), "fn main() {}");

    // Writing to protected/.git/HEAD or creating a new file in .git MUST fail.
    let denied_new = protected.join("injected");
    let deny_out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("printf 'pwned' > '{}'", denied_new.display()),
            ],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_ne!(
        deny_out.exit_code,
        Some(0),
        "deny_write_root did not block nested write!"
    );
    assert!(!denied_new.exists());
    assert_eq!(
        fs::read_to_string(&head_file).unwrap(),
        "ref: refs/heads/main\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_roots_enforced_and_outside_reads_blocked() {
    let base = TestDir::new("read-roots");
    let public_dir = base.path.join("public");
    let secret_dir = base.path.join("secret");
    fs::create_dir_all(&public_dir).unwrap();
    fs::create_dir_all(&secret_dir).unwrap();

    let public_file = public_dir.join("hello.txt");
    let secret_file = secret_dir.join("token.txt");
    fs::write(&public_file, "PUBLIC-CONTENT").unwrap();
    fs::write(&secret_file, "TOP-SECRET-TOKEN").unwrap();

    let Some(sandbox) = make_confined_sandbox(
        &base,
        FsPolicy {
            read_roots: vec![public_dir.clone()],
            write_roots: vec![],
            deny_write_roots: vec![],
        },
    ) else {
        return;
    };

    let ok = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), format!("cat '{}'", public_file.display())],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_eq!(ok.exit_code, Some(0), "stderr={}", ok.stderr);
    assert_eq!(ok.stdout, "PUBLIC-CONTENT");

    let denied = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), format!("cat '{}'", secret_file.display())],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_ne!(denied.exit_code, Some(0));
    assert!(!denied.stdout.contains("TOP-SECRET-TOKEN"));
}

#[cfg(unix)]
#[tokio::test]
async fn network_none_blocks_and_online_allows_tcp_connections() {
    use std::io::Write;
    use std::net::TcpListener;

    let base = TestDir::new("network");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    // Start a tiny local TCP server that sends "PONG\n" on every connection.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        for _ in 0..4 {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(b"PONG\n");
            }
        }
    });

    // Prefer `/usr/bin/nc` (macOS & many Linux distros) or `/usr/bin/python3`.
    let probe_cmd = if PathBuf::from("/usr/bin/nc").is_file() {
        format!("/usr/bin/nc -w 2 127.0.0.1 {port}")
    } else {
        format!(
            "python3 -c \"import socket; s=socket.create_connection(('127.0.0.1',{port}),2); print(s.recv(16).decode())\""
        )
    };

    // NetworkMode::None MUST fail to reach 127.0.0.1:<port>.
    let blocked = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), probe_cmd.clone()],
            network: Some(NetworkMode::None),
            timeouts: Some(TimeoutPolicy {
                total_ms: Some(5_000),
                ..TimeoutPolicy::default()
            }),
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert!(
        !blocked.stdout.contains("PONG"),
        "NetworkMode::None allowed TCP connection! stdout={:?} stderr={:?}",
        blocked.stdout,
        blocked.stderr
    );

    // NetworkMode::Online MUST succeed reaching 127.0.0.1:<port>.
    let allowed = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), probe_cmd],
            network: Some(NetworkMode::Online),
            timeouts: Some(TimeoutPolicy {
                total_ms: Some(5_000),
                ..TimeoutPolicy::default()
            }),
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert!(
        allowed.stdout.contains("PONG"),
        "NetworkMode::Online failed to connect: code={:?} stdout={:?} stderr={:?}",
        allowed.exit_code,
        allowed.stdout,
        allowed.stderr
    );

    drop(server);
}

#[cfg(unix)]
#[tokio::test]
async fn env_policy_inherit_and_clean_are_enforced() {
    let base = TestDir::new("env-policy");
    let Some(base_sb) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    // Clean policy drops unlisted host vars and forwards only pass_through + set + scratch.
    let clean_sb = base_sb
        .derive(|cfg| {
            cfg.env = EnvPolicy::Clean {
                pass_through: vec!["PATH".to_string()],
                set: BTreeMap::from([("CADRE_CLEAN_SET".to_string(), "yes".to_string())]),
            };
        })
        .unwrap();

    let out = clean_sb
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "echo SET=$CADRE_CLEAN_SET HOME=$HOME USER=${USER:-unset}".to_string(),
            ],
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "stderr={}", out.stderr);
    assert!(out.stdout.contains("SET=yes"));
    assert!(out.stdout.contains("USER=unset"), "stdout={}", out.stdout);
}

#[cfg(unix)]
#[tokio::test]
async fn three_axis_timeouts_total_inactivity_and_progress() {
    let base = TestDir::new("timeouts");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    // 1. Total timeout fires on long sleep.
    let total_out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            timeouts: Some(TimeoutPolicy {
                total_ms: Some(150),
                kill_grace_ms: 100,
                ..TimeoutPolicy::default()
            }),
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_eq!(total_out.timed_out, Some(TimeoutAxis::Total));

    // 2. Inactivity timeout fires when process stops emitting output.
    let inact_out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo start; sleep 30".to_string()],
            timeouts: Some(TimeoutPolicy {
                total_ms: Some(10_000),
                inactivity_ms: Some(150),
                kill_grace_ms: 100,
                ..TimeoutPolicy::default()
            }),
            ..ExecRequest::new("")
        })
        .await
        .unwrap();
    assert_eq!(inact_out.timed_out, Some(TimeoutAxis::Inactivity));
    assert!(inact_out.stdout.contains("start"));

    // 3. Progress timeout: note_progress() keeps child alive past progress_ms.
    let mut child = sandbox
        .spawn(SpawnRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 0.35; echo done".to_string()],
            timeouts: Some(TimeoutPolicy {
                total_ms: Some(5_000),
                progress_ms: Some(200),
                kill_grace_ms: 100,
                ..TimeoutPolicy::default()
            }),
            pipe_stdin: false,
            ..SpawnRequest::new("")
        })
        .unwrap();

    let tracker = child.timeout_tracker();
    let pinger = tokio::spawn(async move {
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(80)).await;
            tracker.note_progress();
        }
    });

    let mut stdout = child.take_stdout().unwrap();
    let mut captured = String::new();
    let read_task = tokio::spawn(async move {
        let _ = stdout.read_to_string(&mut captured).await;
        captured
    });

    let status = child
        .wait()
        .await
        .expect("progress-pinged child should succeed");
    pinger.abort();
    let captured = read_task.await.unwrap();
    assert!(status.success());
    assert!(captured.contains("done"));
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_kills_entire_process_tree() {
    let base = TestDir::new("cancel-tree");
    let work = base.path.join("work");
    fs::create_dir_all(&work).unwrap();
    let pid_file = work.join("grandchild.pid");

    let Some(sandbox) = make_confined_sandbox(
        &base,
        FsPolicy {
            read_roots: vec![],
            write_roots: vec![work.clone()],
            deny_write_roots: vec![],
        },
    ) else {
        return;
    };

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let pid_file_poll = pid_file.clone();

    tokio::spawn(async move {
        for _ in 0..100 {
            if pid_file_poll.exists()
                && fs::read_to_string(&pid_file_poll).is_ok_and(|s| !s.trim().is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel_trigger.cancel();
    });

    let script = format!("sleep 60 & echo $! > '{}' ; wait", pid_file.display());
    let start = Instant::now();
    let out = sandbox
        .exec_with_cancel(
            ExecRequest {
                command: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                timeouts: Some(TimeoutPolicy {
                    kill_grace_ms: 150,
                    ..TimeoutPolicy::default()
                }),
                ..ExecRequest::new("")
            },
            cancel,
        )
        .await
        .unwrap();

    assert!(out.cancelled, "expected cancelled=true");
    assert!(start.elapsed() < Duration::from_secs(5));

    let gc_pid: i32 = fs::read_to_string(&pid_file)
        .expect("grandchild pid file written")
        .trim()
        .parse()
        .expect("valid grandchild pid");

    // Wait briefly for OS reaping, then confirm grandchild PID is dead.
    let mut alive = true;
    for _ in 0..25 {
        // SAFETY: `kill(pid, 0)` probes process existence without delivering a signal.
        let rc = unsafe { libc::kill(gc_pid, 0) };
        if rc != 0 {
            alive = false;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive, "grandchild PID {gc_pid} survived cancellation!");
}

#[cfg(unix)]
#[tokio::test]
async fn spawn_streams_stdin_stdout_and_stderr() {
    let base = TestDir::new("spawn-stream");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    let mut child = sandbox
        .spawn(SpawnRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "read line; echo \"OUT:$line\"; echo \"ERR:$line\" >&2".to_string(),
            ],
            pipe_stdin: true,
            ..SpawnRequest::new("")
        })
        .unwrap();

    let mut stdin = child.take_stdin().unwrap();
    let mut stdout = child.take_stdout().unwrap();
    let mut stderr = child.take_stderr().unwrap();

    stdin.write_all(b"hello-stream\n").await.unwrap();
    stdin.shutdown().await.unwrap();
    drop(stdin);

    let mut out_str = String::new();
    let mut err_str = String::new();
    stdout.read_to_string(&mut out_str).await.unwrap();
    stderr.read_to_string(&mut err_str).await.unwrap();

    let status = child.wait().await.unwrap();
    assert!(status.success());
    assert_eq!(out_str.trim(), "OUT:hello-stream");
    assert_eq!(err_str.trim(), "ERR:hello-stream");
}

#[cfg(unix)]
#[tokio::test]
async fn bounded_post_exit_pipe_drain_under_confinement() {
    let base = TestDir::new("post-exit-drain");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    let start = Instant::now();
    let out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "echo before-fork; (sleep 30) &".to_string(),
            ],
            timeouts: Some(TimeoutPolicy {
                post_exit_drain_ms: 150,
                ..TimeoutPolicy::default()
            }),
            ..ExecRequest::new("")
        })
        .await
        .unwrap();

    assert_eq!(out.exit_code, Some(0));
    assert!(out.stdout.contains("before-fork"));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "post-exit drain hung under confinement: elapsed={:?}",
        start.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn max_output_bytes_truncates_under_confinement() {
    let base = TestDir::new("max-output");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    let out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "dd if=/dev/zero bs=1024 count=64 2>/dev/null | tr '\\0' 'X'".to_string(),
            ],
            max_output_bytes: Some(2048),
            ..ExecRequest::new("")
        })
        .await
        .unwrap();

    assert_eq!(out.exit_code, Some(0));
    assert!(out.stdout_truncated);
    assert_eq!(out.stdout.len(), 2048);
}

#[cfg(unix)]
#[tokio::test]
async fn progress_timeout_fires_when_unpinged() {
    let base = TestDir::new("progress-expire");
    let Some(sandbox) = make_confined_sandbox(&base, FsPolicy::default()) else {
        return;
    };

    let out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            timeouts: Some(TimeoutPolicy {
                total_ms: Some(10_000),
                inactivity_ms: Some(10_000),
                progress_ms: Some(150),
                kill_grace_ms: 100,
                ..TimeoutPolicy::default()
            }),
            ..ExecRequest::new("")
        })
        .await
        .unwrap();

    assert_eq!(out.timed_out, Some(TimeoutAxis::Progress));
}

#[test]
fn sandbox_derive_does_not_mutate_parent() {
    let base = TestDir::new("derive");
    let parent = Sandbox::new(SandboxConfig {
        mode: SandboxMode::Disabled,
        network: NetworkMode::Online,
        scratch_base_dir: base.path.join("scratch"),
        ..SandboxConfig::default()
    })
    .unwrap();

    let child = parent
        .derive(|cfg| {
            cfg.network = NetworkMode::None;
            cfg.max_output_bytes = 4096;
        })
        .unwrap();

    assert_eq!(parent.config().network, NetworkMode::Online);
    assert_eq!(child.config().network, NetworkMode::None);
    assert_eq!(child.config().max_output_bytes, 4096);
    assert_ne!(parent.config().max_output_bytes, 4096);
}

#[test]
fn wire_types_generate_complete_json_schemas() {
    let schemas = [
        serde_json::to_value(schema_for!(SandboxConfig)).unwrap(),
        serde_json::to_value(schema_for!(SandboxMode)).unwrap(),
        serde_json::to_value(schema_for!(DockerConfig)).unwrap(),
        serde_json::to_value(schema_for!(FsPolicy)).unwrap(),
        serde_json::to_value(schema_for!(NetworkMode)).unwrap(),
        serde_json::to_value(schema_for!(EnvPolicy)).unwrap(),
        serde_json::to_value(schema_for!(TimeoutPolicy)).unwrap(),
        serde_json::to_value(schema_for!(ScratchFile)).unwrap(),
        serde_json::to_value(schema_for!(ExecRequest)).unwrap(),
        serde_json::to_value(schema_for!(SpawnRequest)).unwrap(),
        serde_json::to_value(schema_for!(cadre_sandbox::ExecOutput)).unwrap(),
        serde_json::to_value(schema_for!(VerifyResult)).unwrap(),
        serde_json::to_value(schema_for!(SandboxError)).unwrap(),
    ];

    for schema in &schemas {
        assert!(schema.is_object(), "schema must be a JSON object");
    }
}
