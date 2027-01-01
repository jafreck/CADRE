//! Real OS confinement integration tests for `cadre-sandbox`.
//!
//! Enforces strict confinement assertions whenever `CADRE_REQUIRE_CONFINEMENT=1`
//! is set (as in CI on macOS, Linux, and Windows).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
#[cfg(unix)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use cadre_sandbox::{
    ExecRequest, FsPolicy, NetworkPolicy, Sandbox, SandboxMechanism, SandboxOptions, SpawnRequest,
    resolve_helper_path,
};
#[cfg(unix)]
use cadre_sandbox::{
    LoopbackListener, OutputCaptureOptions, SandboxOverrides, TimeoutAxis, TimeoutPolicy,
    ToolchainPreset,
};
use tokio::net::TcpListener;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        cadre_sandbox::make_tree_removable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn require_confinement() -> bool {
    std::env::var("CADRE_REQUIRE_CONFINEMENT")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn ensure_helper_binary() -> PathBuf {
    static HELPER: OnceLock<PathBuf> = OnceLock::new();
    HELPER
        .get_or_init(|| {
            if let Ok(found) = resolve_helper_path(None) {
                return found;
            }
            let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..");
            let status = Command::new("cargo")
                .args(["build", "--bin", "cadre-helper"])
                .current_dir(&workspace_root)
                .status()
                .expect("failed to build cadre-helper for integration tests");
            assert!(status.success(), "cargo build --bin cadre-helper failed");
            resolve_helper_path(None).expect("cadre-helper should be discoverable after build")
        })
        .clone()
}

async fn make_confined_sandbox(scratch_dir: &Path, fs_policy: FsPolicy) -> Option<Sandbox> {
    let helper = ensure_helper_binary();
    let sandbox = Sandbox::new(
        SandboxOptions::new(scratch_dir)
            .fs_policy(fs_policy)
            .helper_path(helper),
    )
    .expect("platform sandbox construction should succeed");

    let health = sandbox.check_health().await;
    if !health.ok {
        assert!(
            !require_confinement(),
            "CADRE_REQUIRE_CONFINEMENT=1 set, but confinement health check failed: {:?}",
            health.reason
        );
        return None;
    }
    Some(sandbox)
}

#[tokio::test]
async fn verify_and_check_health_pass_under_real_os_confinement() {
    let tmp = TempDir::new("cadre-it-verify");
    let scratch = tmp.path().join("scratch");
    let helper = ensure_helper_binary();
    let sandbox = Sandbox::new(SandboxOptions::new(&scratch).helper_path(helper)).unwrap();

    match sandbox.verify().await {
        Ok(res) => {
            assert!(res.ok);
            assert!(res.confined);
            if cfg!(target_os = "macos") {
                assert_eq!(res.mechanism, SandboxMechanism::Seatbelt);
            } else if cfg!(target_os = "linux") {
                assert_eq!(res.mechanism, SandboxMechanism::Bwrap);
            } else if cfg!(windows) {
                assert_eq!(res.mechanism, SandboxMechanism::AppContainer);
            }
        }
        Err(err) => {
            assert!(
                !require_confinement(),
                "CADRE_REQUIRE_CONFINEMENT=1 requires Sandbox::verify() to pass, got: {err}"
            );
        }
    }
}

#[tokio::test]
async fn confined_enforces_write_allowed_write_denied_and_git_marker_protection() {
    let tmp = TempDir::new("cadre-it-fs");
    let scratch = tmp.path().join("scratch");
    let allowed = tmp.path().join("allowed");
    let forbidden = tmp.path().join("forbidden");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&forbidden).unwrap();
    // Create a `.git` worktree marker file inside `allowed`.
    let dot_git = allowed.join(".git");
    fs::write(&dot_git, "gitdir: /tmp/fake-gitdir\n").unwrap();

    let Some(sandbox) = make_confined_sandbox(&scratch, FsPolicy::new()).await else {
        return;
    };
    let helper = ensure_helper_binary();

    // 1. Write inside writable root succeeds.
    let ok_file = allowed.join("hello.txt");
    let pos = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new(helper.to_string_lossy(), &allowed)
                .args(["probe", "write", &ok_file.to_string_lossy()])
                .writable_roots([&allowed])
                .readable_roots([&helper]),
        ))
        .await
        .unwrap();
    assert_eq!(pos.exit_code, 0, "stderr: {}", pos.stderr);
    assert_eq!(fs::read_to_string(&ok_file).unwrap(), "ok");

    // 2. Write inside readable-only root is denied by the OS kernel.
    let denied_file = forbidden.join("escaped.txt");
    let neg = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new(helper.to_string_lossy(), &allowed)
                .args(["probe", "write", &denied_file.to_string_lossy()])
                .writable_roots([&allowed])
                .readable_roots([&forbidden, &helper]),
        ))
        .await
        .unwrap();
    assert_ne!(neg.exit_code, 0, "write to forbidden dir must fail");
    assert!(!denied_file.exists(), "forbidden file must not be created");

    // 3. Overwriting `.git` marker inside a writable worktree is denied by the OS kernel.
    let git_write = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new(helper.to_string_lossy(), &allowed)
                .args(["probe", "write", &dot_git.to_string_lossy()])
                .writable_roots([&allowed])
                .readable_roots([&helper]),
        ))
        .await
        .unwrap();
    assert_ne!(git_write.exit_code, 0, "overwriting .git marker must fail");
    assert_eq!(
        fs::read_to_string(&dot_git).unwrap(),
        "gitdir: /tmp/fake-gitdir\n"
    );
}

#[tokio::test]
async fn confined_offline_network_blocks_host_loopback_connect() {
    let tmp = TempDir::new("cadre-it-net");
    let scratch = tmp.path().join("scratch");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let Some(sandbox) = make_confined_sandbox(&scratch, FsPolicy::new()).await else {
        return;
    };
    let helper = ensure_helper_binary();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });

    let offline = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new(helper.to_string_lossy(), &work)
                .args([
                    "probe",
                    "connect",
                    "127.0.0.1",
                    &port.to_string(),
                    "--timeout-ms",
                    "2000",
                ])
                .network(NetworkPolicy::none())
                .writable_roots([&work])
                .readable_roots([&helper]),
        ))
        .await
        .unwrap();
    assert_ne!(
        offline.exit_code, 0,
        "offline confined process must not reach host loopback port {port}"
    );

    #[cfg(target_os = "macos")]
    {
        // Under macOS Seatbelt, `NetworkPolicy::loopback()` permits localhost:* while keeping external blocked.
        let loopback_ok = sandbox
            .exec(ExecRequest::from_spawn(
                SpawnRequest::new(helper.to_string_lossy(), &work)
                    .args([
                        "probe",
                        "connect",
                        "127.0.0.1",
                        &port.to_string(),
                        "--timeout-ms",
                        "2000",
                    ])
                    .network(NetworkPolicy::loopback())
                    .writable_roots([&work])
                    .readable_roots([&helper]),
            ))
            .await
            .unwrap();
        assert_eq!(
            loopback_ok.exit_code, 0,
            "macOS Seatbelt loopback mode should permit localhost connect; stderr: {}",
            loopback_ok.stderr
        );
    }

    accept_task.abort();
}

#[cfg(unix)]
#[test]
#[ignore = "child probe invoked by confined_loopback_listener_fd_handoff_works_in_offline_mode"]
fn verify_confined_listener_fds_child() {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
    use std::os::fd::{FromRawFd, RawFd};

    if std::env::var_os("CADRE_FD_VERIFY_CHILD").is_none() {
        return;
    }

    let expected_names = std::env::var("CADRE_FD_VERIFY_EXPECTED_NAMES").unwrap();
    let listen_fds: usize = std::env::var("LISTEN_FDS").unwrap().parse().unwrap();
    let listen_fdnames = std::env::var("LISTEN_FDNAMES").unwrap();
    assert_eq!(listen_fdnames, expected_names);
    let names: Vec<&str> = listen_fdnames.split(':').collect();
    assert_eq!(listen_fds, names.len());

    let ports_raw = std::env::var("CADRE_LOOPBACK_PORTS").unwrap();
    let ports: serde_json::Value = serde_json::from_str(&ports_raw).unwrap();

    for (idx, name) in names.iter().enumerate() {
        let fd: RawFd = 3 + i32::try_from(idx).unwrap();
        let expected_port = u16::try_from(ports[*name].as_u64().unwrap()).unwrap();
        assert!(expected_port > 0, "listener `{name}` must report port > 0");

        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(
            flags >= 0,
            "FD {fd} ({name}) is not open: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(
            flags & libc::O_NONBLOCK,
            0,
            "FD {fd} ({name}) must be blocking (O_NONBLOCK == 0)"
        );

        let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_in>()).unwrap();
        let rc = unsafe {
            libc::getsockname(fd, (&raw mut addr).cast::<libc::sockaddr>(), &raw mut len)
        };
        assert_eq!(
            rc,
            0,
            "getsockname failed on FD {fd} ({name}): {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(i32::from(addr.sin_family), libc::AF_INET);
        assert_eq!(
            Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
            Ipv4Addr::LOCALHOST
        );
        assert_eq!(u16::from_be(addr.sin_port), expected_port);

        // SAFETY: FD `fd` was inherited as a valid listening TCP socket for this child.
        let listener = unsafe { TcpListener::from_raw_fd(fd) };
        let name_owned = (*name).to_owned();
        let client_thread = std::thread::spawn(move || {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, expected_port)).unwrap();
            stream
                .write_all(format!("ping:{name_owned}").as_bytes())
                .unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            assert_eq!(reply, format!("pong:{name_owned}"));
        });
        let (mut server_stream, _) = listener.accept().unwrap();
        let mut req = String::new();
        server_stream.read_to_string(&mut req).unwrap();
        assert_eq!(req, format!("ping:{name}"));
        server_stream
            .write_all(format!("pong:{name}").as_bytes())
            .unwrap();
        drop(server_stream);
        client_thread.join().unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn confined_loopback_listener_fd_handoff_works_in_offline_mode() {
    let tmp = TempDir::new("cadre-it-listener");
    let scratch = tmp.path().join("scratch");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let Some(sandbox) = make_confined_sandbox(&scratch, FsPolicy::new()).await else {
        return;
    };
    let self_exe = std::env::current_exe().unwrap();

    // Offline confinement with two inherited pre-bound loopback listeners at FDs 3 and 4.
    let res = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new(self_exe.to_string_lossy(), &work)
                .args([
                    "--exact",
                    "verify_confined_listener_fds_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env_var("CADRE_FD_VERIFY_CHILD", "1")
                .env_var("CADRE_FD_VERIFY_EXPECTED_NAMES", "svc:health")
                .network(NetworkPolicy::none_with_listeners(vec![
                    LoopbackListener::new("svc"),
                    LoopbackListener::new("health"),
                ]))
                .writable_roots([&work])
                .readable_roots([&self_exe]),
        ))
        .await
        .unwrap();

    assert_eq!(
        res.exit_code, 0,
        "stdout: {}\nstderr: {}",
        res.stdout, res.stderr
    );
}

#[cfg(unix)]
#[tokio::test]
async fn confined_scratch_files_presets_and_spawn_cancellation_work() {
    let tmp = TempDir::new("cadre-it-lifecycle");
    let scratch = tmp.path().join("scratch");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let Some(sandbox) = make_confined_sandbox(&scratch, FsPolicy::new()).await else {
        return;
    };

    // 1. Seeded scratch file exists in $HOME with mode 0600, and implicit toolchains are NOT set.
    let res = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new("/bin/sh", &work)
                .args([
                    "-c",
                    "cat \"$HOME/.cred/token\"; printf '|%s|%s' \"${DEVELOPER_DIR:-}\" \"${RUSTUP_HOME:-}\"",
                ])
                .writable_roots([&work])
                .scratch_file(".cred/token", "secret-val"),
        ))
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
    assert_eq!(res.stdout, "secret-val||");

    // Verify per-invocation scratch directory was cleaned up after exec completed.
    let leftover_inv_dirs: Vec<_> = fs::read_dir(&scratch)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("inv-"))
        .collect();
    assert!(
        leftover_inv_dirs.is_empty(),
        "per-invocation scratch dir leaked: {leftover_inv_dirs:?}"
    );

    // 2. Opt-in derived preset attaches RUSTUP_HOME without mutating parent sandbox.
    let rust_sbx = sandbox.derive(SandboxOverrides {
        presets: vec![ToolchainPreset::rust_cargo_offline()],
        ..SandboxOverrides::default()
    });
    let rust_env = rust_sbx
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new("/bin/sh", &work)
                .args(["-c", "printf '%s' \"${RUSTUP_AUTO_INSTALL:-}\""])
                .writable_roots([&work]),
        ))
        .await
        .unwrap();
    assert_eq!(rust_env.exit_code, 0);
    assert_eq!(rust_env.stdout, "0");

    // 3. ConfinedChild cancellation and total timeout.
    let child = sandbox
        .spawn(
            SpawnRequest::new("/bin/sh", &work)
                .args(["-c", "sleep 30"])
                .writable_roots([&work])
                .timeout(TimeoutPolicy::from_millis(Some(10_000), None, None)),
        )
        .await
        .unwrap();
    assert!(child.pid().is_some());
    let handle = child.progress_handle();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        handle.cancel(Some("aborted test".to_owned()));
    });
    let cancel_res = child
        .wait_with_output(OutputCaptureOptions::default())
        .await
        .unwrap();
    canceller.await.unwrap();
    assert!(cancel_res.cancelled);
    assert!(!cancel_res.timed_out);
    assert_eq!(cancel_res.cancel_reason.as_deref(), Some("aborted test"));

    // 4. Total timeout under confinement.
    let timeout_res = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new("/bin/sh", &work)
                .args(["-c", "sleep 10"])
                .writable_roots([&work])
                .timeout(TimeoutPolicy::from_millis(Some(150), None, None)),
        ))
        .await
        .unwrap();
    assert!(timeout_res.timed_out);
    assert!(!timeout_res.cancelled);
    assert_eq!(timeout_res.timeout_axis, Some(TimeoutAxis::Total));
}
