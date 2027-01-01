//! End-to-end tests for the real `cadre-helper` binary (`probe`, `relay forward`,
//! `relay listen`) and gated Docker E2E tests (`CADRE_E2E_DOCKER=1`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use cadre_sandbox::resolve_helper_path;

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
                .expect("failed to build cadre-helper");
            assert!(status.success(), "cargo build --bin cadre-helper failed");
            resolve_helper_path(None).expect("cadre-helper should exist after build")
        })
        .clone()
}

#[test]
fn cadre_helper_cli_version_help_and_probe_e2e() {
    let helper = ensure_helper_binary();
    let ver = Command::new(&helper).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).starts_with("cadre-helper "));

    let stray = Command::new(&helper)
        .args(["--version", "extra"])
        .output()
        .unwrap();
    assert_eq!(stray.status.code(), Some(2));

    let tmp = TempDir::new("cadre-helper-probe-e2e");
    let target = tmp.path().join("ok.txt");
    let write_out = Command::new(&helper)
        .args(["probe", "write", &target.to_string_lossy()])
        .output()
        .unwrap();
    assert!(write_out.status.success());
    assert_eq!(fs::read_to_string(&target).unwrap(), "ok");
}

#[cfg(unix)]
#[test]
#[ignore = "child probe invoked by cadre_helper_relay_listen_e2e_hands_off_fds_3_and_4"]
fn verify_inherited_listener_fds_child() {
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

        // Verify FD is genuinely open and in blocking mode (O_NONBLOCK cleared).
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

        // Verify getsockname matches 127.0.0.1:<expected_port>.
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

        // Verify FD is an active listening TCP socket that accepts a real connection.
        // SAFETY: FD `fd` was inherited as a valid listening TCP socket for this child.
        let listener = unsafe { TcpListener::from_raw_fd(fd) };
        assert_eq!(listener.local_addr().unwrap().port(), expected_port);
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
#[test]
fn cadre_helper_relay_listen_e2e_hands_off_fds_3_and_4() {
    let helper = ensure_helper_binary();
    let self_exe = std::env::current_exe().unwrap();
    let out = Command::new(&helper)
        .env("CADRE_FD_VERIFY_CHILD", "1")
        .env("CADRE_FD_VERIFY_EXPECTED_NAMES", "mcp:health")
        .args([
            "relay",
            "listen",
            "--names",
            "mcp,health",
            "--",
            &self_exe.to_string_lossy(),
            "--exact",
            "verify_inherited_listener_fds_child",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cadre_helper_relay_forward_e2e_bridges_tcp_through_unix_to_host_tcp() {
    use cadre_sandbox::drivers::bwrap::HostPortForwarderSet;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let helper = ensure_helper_binary();

    // 1. Start a host TCP server on an ephemeral port.
    let host_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_port = host_srv.local_addr().unwrap().port();
    let host_task = tokio::spawn(async move {
        let (mut sock, _) = host_srv.accept().await.unwrap();
        let mut req = Vec::new();
        sock.read_to_end(&mut req).await.unwrap();
        let mut resp = b"from-host:".to_vec();
        resp.extend_from_slice(&req);
        sock.write_all(&resp).await.unwrap();
        let _ = sock.shutdown().await;
    });

    // 2. Bind a short-path Unix forwarder bridging `p<unused_port>.sock` -> host_port.
    // Find a free port for `cadre-helper relay forward` to bind on 127.0.0.1.
    let free_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let forwarder = HostPortForwarderSet::open(&[host_port], None).unwrap();
    // Symlink `p<free_port>.sock` -> `p<host_port>.sock` so relay forward binds `free_port`
    // locally without colliding with `host_port` on the same loopback namespace.
    let alias_sock = forwarder.socket_dir.join(format!("p{free_port}.sock"));
    std::os::unix::fs::symlink(&forwarder.socket_paths[&host_port], &alias_sock).unwrap();

    // 3. Run `cadre-helper relay forward` with a short-lived child while Rust's own
    // TcpStream tests the full TCP -> cadre-helper -> Unix -> HostPortForwarderSet -> Host TCP path!
    let mut relay_child = tokio::process::Command::new(&helper)
        .args([
            "relay",
            "forward",
            "--socket-dir",
            &forwarder.socket_dir.to_string_lossy(),
            "--ports",
            &free_port.to_string(),
            "--",
            "/bin/sh",
            "-c",
            "sleep 10",
        ])
        .spawn()
        .unwrap();

    // Retry briefly until `cadre-helper relay forward` binds 127.0.0.1:<free_port>.
    let mut client = None;
    for _ in 0..40 {
        if let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", free_port)).await {
            client = Some(stream);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let mut client = client.expect("cadre-helper relay forward did not bind local TCP port");
    client.write_all(b"hello-relay").await.unwrap();
    client.shutdown().await.unwrap();

    let mut received = Vec::new();
    client.read_to_end(&mut received).await.unwrap();
    assert_eq!(received, b"from-host:hello-relay");

    let _ = relay_child.kill().await;
    let _ = relay_child.wait().await;
    host_task.await.unwrap();
    drop(forwarder);
}

#[cfg(feature = "docker")]
#[tokio::test]
async fn docker_sandbox_e2e_verify_and_exec() {
    use cadre_sandbox::{
        DockerSandboxDriver, DockerSandboxDriverOptions, ExecRequest, NetworkPolicy, Sandbox,
        SandboxOptions, SpawnRequest,
    };
    use std::sync::Arc;

    let enabled =
        std::env::var("CADRE_E2E_DOCKER").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !enabled {
        return;
    }

    let image =
        std::env::var("CADRE_E2E_DOCKER_IMAGE").unwrap_or_else(|_| "node:26-slim".to_owned());
    let tmp = TempDir::new("cadre-it-docker");
    let scratch = tmp.path().join("scratch");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work).unwrap();

    let driver =
        Arc::new(DockerSandboxDriver::new(DockerSandboxDriverOptions::new(image)).unwrap());
    let sandbox = Sandbox::new(SandboxOptions::new(&scratch).driver(driver)).unwrap();

    let check = sandbox
        .verify()
        .await
        .expect("Docker Sandbox::verify() failed");
    assert!(check.ok);
    assert!(check.confined);

    let res = sandbox
        .exec(ExecRequest::from_spawn(
            SpawnRequest::new("sh", &work)
                .args(["-c", "printf 'docker-ok' > out.txt && cat out.txt"])
                .network(NetworkPolicy::none())
                .writable_roots([&work]),
        ))
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
    assert_eq!(res.stdout, "docker-ok");
    assert_eq!(
        fs::read_to_string(work.join("out.txt")).unwrap(),
        "docker-ok"
    );
}
