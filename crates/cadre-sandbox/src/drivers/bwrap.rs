//! Linux bubblewrap (`/usr/bin/bwrap`) confinement driver and host-side Unix
//! domain socket forwarders for isolated loopback port forwarding.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::drivers::{BoxFuture, PreparedSpawn, SandboxDriver, is_executable_at};
use crate::error::SandboxError;
use crate::policy::{is_path_inside, is_path_inside_with_case};
use crate::process::{ConfinedChild, ProcessSpawnRequest};
use crate::types::{SandboxCapabilities, SandboxMechanism};

/// Platform `sockaddr_un.sun_path` safe byte cap (excluding trailing NUL).
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

/// Inputs used to synthesize Linux `bwrap` command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxBwrapArgsInput {
    pub online: bool,
    pub cwd: String,
    pub read_roots: Vec<String>,
    pub writable_dirs: Vec<String>,
    pub read_only_paths: Vec<String>,
}

/// Build the `bwrap` argument vector (ending at `--`) for a confined Linux invocation.
pub fn build_linux_bwrap_args(input: &LinuxBwrapArgsInput) -> Vec<String> {
    let mut args = vec![
        "--unshare-all".to_owned(),
        "--unshare-user".to_owned(),
        "--disable-userns".to_owned(),
        "--die-with-parent".to_owned(),
        "--new-session".to_owned(),
        "--cap-drop".to_owned(),
        "ALL".to_owned(),
    ];
    if input.online {
        args.push("--share-net".to_owned());
    }
    let dev_root = Path::new("/dev");
    for root in &input.read_roots {
        if !is_path_inside_with_case(dev_root, Path::new(root), false) {
            args.push("--ro-bind".to_owned());
            args.push(root.clone());
            args.push(root.clone());
        }
    }
    args.push("--proc".to_owned());
    args.push("/proc".to_owned());
    args.push("--dev".to_owned());
    args.push("/dev".to_owned());

    for writable in &input.writable_dirs {
        args.push("--bind".to_owned());
        args.push(writable.clone());
        args.push(writable.clone());
    }
    for ro in &input.read_only_paths {
        args.push("--ro-bind".to_owned());
        args.push(ro.clone());
        args.push(ro.clone());
    }
    args.push("--chdir".to_owned());
    args.push(input.cwd.clone());
    args.push("--".to_owned());
    args
}

/// Build `cadre-helper relay forward` arguments executed inside the `bwrap` namespace.
pub fn build_helper_relay_forward_args(
    socket_dir: &Path,
    ports: &[u16],
    target_command: &str,
    target_args: &[String],
) -> Vec<String> {
    let ports_csv = ports
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut args = Vec::with_capacity(8 + target_args.len());
    args.push("relay".to_owned());
    args.push("forward".to_owned());
    args.push("--socket-dir".to_owned());
    args.push(socket_dir.to_string_lossy().into_owned());
    args.push("--ports".to_owned());
    args.push(ports_csv);
    args.push("--".to_owned());
    args.push(target_command.to_owned());
    args.extend(target_args.iter().cloned());
    args
}

/// Build `cadre-helper relay listen` arguments executed inside the `bwrap` namespace.
pub fn build_helper_relay_listen_args(
    listener_names: &[String],
    target_command: &str,
    target_args: &[String],
) -> Vec<String> {
    let mut args = Vec::with_capacity(6 + target_args.len());
    args.push("relay".to_owned());
    args.push("listen".to_owned());
    args.push("--names".to_owned());
    args.push(listener_names.join(","));
    args.push("--".to_owned());
    args.push(target_command.to_owned());
    args.extend(target_args.iter().cloned());
    args
}

/// Socket file name for a forwarded host TCP port (`p<port>.sock`).
pub fn host_port_forward_socket_name(port: u16) -> String {
    format!("p{port}.sock")
}

#[cfg(unix)]
mod unix_forwarder {
    use super::{MAX_UNIX_SOCKET_PATH_BYTES, host_port_forward_socket_name};
    use crate::error::SandboxError;
    use crate::loopback::validate_forward_host_ports;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tokio::net::{TcpStream, UnixListener};
    use tokio::task::JoinHandle;
    use uuid::Uuid;

    /// Host-side Unix domain socket listeners forwarding accepted connections to
    /// declared `127.0.0.1:<port>` host endpoints. Cleaned up automatically on `Drop`.
    #[derive(Debug)]
    pub struct HostPortForwarderSet {
        pub socket_dir: PathBuf,
        pub ports: Vec<u16>,
        pub socket_paths: BTreeMap<u16, PathBuf>,
        owned_socket_dir: bool,
        tasks: Vec<JoinHandle<()>>,
    }

    impl HostPortForwarderSet {
        /// Bind one private (`0o600`) Unix socket per host port inside a short
        /// runtime directory guaranteed to stay within `sun_path` limits.
        pub fn open(ports: &[u16], custom_dir: Option<&Path>) -> Result<Self, SandboxError> {
            let validated = validate_forward_host_ports(ports)?;
            let (socket_dir, owned_socket_dir) = match custom_dir {
                Some(dir) => {
                    for &port in &validated {
                        let sock = dir.join(host_port_forward_socket_name(port));
                        if sock.to_string_lossy().len() > MAX_UNIX_SOCKET_PATH_BYTES {
                            return Err(SandboxError::PolicyDenied(format!(
                                "Unix socket path exceeds {MAX_UNIX_SOCKET_PATH_BYTES}-byte limit: {}",
                                sock.display()
                            )));
                        }
                    }
                    fs::create_dir_all(dir).map_err(|err| {
                        SandboxError::ProcessFailed(format!(
                            "failed to create socket dir {}: {err}",
                            dir.display()
                        ))
                    })?;
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                    (dir.to_path_buf(), false)
                }
                None => (create_short_socket_dir()?, true),
            };

            let mut socket_paths = BTreeMap::new();
            let mut tasks: Vec<JoinHandle<()>> = Vec::with_capacity(validated.len());

            for &port in &validated {
                let sock_path = socket_dir.join(host_port_forward_socket_name(port));
                let _ = fs::remove_file(&sock_path);
                let listener = match UnixListener::bind(&sock_path) {
                    Ok(l) => l,
                    Err(err) => {
                        for t in tasks {
                            t.abort();
                        }
                        if owned_socket_dir {
                            let _ = fs::remove_dir_all(&socket_dir);
                        }
                        return Err(SandboxError::ProcessFailed(format!(
                            "failed to bind forwarder socket {}: {err}",
                            sock_path.display()
                        )));
                    }
                };
                let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
                socket_paths.insert(port, sock_path);

                let task = tokio::spawn(async move {
                    while let Ok((mut client, _)) = listener.accept().await {
                        tokio::spawn(async move {
                            if let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", port)).await
                            {
                                let _ =
                                    tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                            }
                        });
                    }
                });
                tasks.push(task);
            }

            Ok(Self {
                socket_dir,
                ports: validated,
                socket_paths,
                owned_socket_dir,
                tasks,
            })
        }
    }

    impl Drop for HostPortForwarderSet {
        fn drop(&mut self) {
            for task in self.tasks.drain(..) {
                task.abort();
            }
            if self.owned_socket_dir {
                let _ = fs::remove_dir_all(&self.socket_dir);
            } else {
                for path in self.socket_paths.values() {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }

    fn create_short_socket_dir() -> Result<PathBuf, SandboxError> {
        let mut candidates = Vec::new();
        if cfg!(target_os = "linux")
            && let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                candidates.push(p);
            }
        }
        candidates.push(std::env::temp_dir());
        candidates.push(PathBuf::from("/tmp"));

        let mut seen = BTreeSet::new();
        for base in candidates {
            let Ok(real_base) = fs::canonicalize(&base) else {
                continue;
            };
            if !seen.insert(real_base.clone()) {
                continue;
            }
            let short_id = &Uuid::new_v4().simple().to_string()[..8];
            let candidate_dir = real_base.join(format!("cf-{short_id}"));
            let worst_case = candidate_dir.join(host_port_forward_socket_name(65535));
            if worst_case.to_string_lossy().len() > MAX_UNIX_SOCKET_PATH_BYTES {
                continue;
            }
            if fs::create_dir(&candidate_dir).is_ok() {
                let _ = fs::set_permissions(&candidate_dir, fs::Permissions::from_mode(0o700));
                return Ok(candidate_dir);
            }
        }
        Err(SandboxError::DriverUnavailable(format!(
            "Unable to allocate a Unix socket directory within the {MAX_UNIX_SOCKET_PATH_BYTES}-byte sun_path limit"
        )))
    }
}

#[cfg(unix)]
pub use unix_forwarder::HostPortForwarderSet;

/// Linux bubblewrap (`/usr/bin/bwrap`) confinement driver.
#[derive(Debug, Default, Clone, Copy)]
pub struct BwrapDriver;

impl BwrapDriver {
    /// Create a new [`BwrapDriver`].
    pub const fn new() -> Self {
        Self
    }
}

fn paths_to_strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

fn collect_existing_ro_overlays(fs: &crate::policy::ResolvedFsPolicy) -> Vec<PathBuf> {
    let mut nested_set = BTreeSet::new();
    let mut existing_ro = Vec::new();
    for p in fs
        .read_only_paths
        .iter()
        .chain(fs.strict_deny_write_roots.iter().filter(|denied| {
            fs.writable_dirs
                .iter()
                .any(|w| *denied != w && is_path_inside(w, denied))
        }))
    {
        if nested_set.insert(p.clone()) && std::fs::symlink_metadata(p).is_ok() {
            existing_ro.push(p.clone());
        }
    }
    existing_ro
}

impl SandboxDriver for BwrapDriver {
    fn mechanism(&self) -> SandboxMechanism {
        SandboxMechanism::Bwrap
    }

    fn confined(&self) -> bool {
        true
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            loopback: true,
            forward_host_ports: true,
            loopback_listeners: true,
        }
    }

    fn check_available(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async {
            if !cfg!(target_os = "linux") {
                return Err(SandboxError::DriverUnavailable(format!(
                    "Linux bwrap confinement is only available on Linux (current OS: {})",
                    std::env::consts::OS
                )));
            }
            if !is_executable_at(Path::new("/usr/bin/bwrap")) {
                return Err(SandboxError::DriverUnavailable(
                    "Linux confinement requires /usr/bin/bwrap".to_owned(),
                ));
            }
            Ok(())
        })
    }

    fn spawn(&self, prepared: PreparedSpawn) -> BoxFuture<'_, Result<ConfinedChild, SandboxError>> {
        Box::pin(async move {
            if !prepared.forward_host_ports.is_empty() && !prepared.listeners.is_empty() {
                return Err(SandboxError::DriverUnavailable(
                    "BwrapDriver cannot combine loopback listeners and forward_host_ports in one invocation"
                        .to_owned(),
                ));
            }

            let mut existing_ro = collect_existing_ro_overlays(&prepared.fs);

            #[cfg(unix)]
            let mut forwarders_guard: Option<HostPortForwarderSet> = None;

            let (bwrap_cmd, bwrap_target_args) = if !prepared.forward_host_ports.is_empty() {
                let helper = prepared.helper_path.as_ref().ok_or_else(|| {
                    SandboxError::HelperMissing(
                        "cadre-helper binary is required for bwrap forward_host_ports".to_owned(),
                    )
                })?;
                #[cfg(unix)]
                {
                    let helper_real =
                        std::fs::canonicalize(helper).unwrap_or_else(|_| helper.clone());
                    let forwarders =
                        HostPortForwarderSet::open(&prepared.forward_host_ports, None)?;
                    existing_ro.push(forwarders.socket_dir.clone());
                    existing_ro.push(helper_real.clone());
                    let relay_args = build_helper_relay_forward_args(
                        &forwarders.socket_dir,
                        &forwarders.ports,
                        &prepared.target_command,
                        &prepared.target_args,
                    );
                    forwarders_guard = Some(forwarders);
                    (helper_real.to_string_lossy().into_owned(), relay_args)
                }
                #[cfg(not(unix))]
                {
                    let _ = helper;
                    return Err(SandboxError::DriverUnavailable(
                        "Host port forwarding over Unix sockets requires Unix".to_owned(),
                    ));
                }
            } else if !prepared.listeners.is_empty() {
                let helper = prepared.helper_path.as_ref().ok_or_else(|| {
                    SandboxError::HelperMissing(
                        "cadre-helper binary is required for bwrap loopback listeners".to_owned(),
                    )
                })?;
                let helper_real = std::fs::canonicalize(helper).unwrap_or_else(|_| helper.clone());
                existing_ro.push(helper_real.clone());
                let names: Vec<String> =
                    prepared.listeners.iter().map(|l| l.name.clone()).collect();
                let relay_args = build_helper_relay_listen_args(
                    &names,
                    &prepared.target_command,
                    &prepared.target_args,
                );
                (helper_real.to_string_lossy().into_owned(), relay_args)
            } else {
                (prepared.target_command, prepared.target_args)
            };

            let mut bwrap_args = build_linux_bwrap_args(&LinuxBwrapArgsInput {
                online: prepared.request.network.is_online(),
                cwd: prepared.cwd.to_string_lossy().into_owned(),
                read_roots: paths_to_strings(&prepared.fs.read_roots),
                writable_dirs: paths_to_strings(&prepared.fs.writable_dirs),
                read_only_paths: paths_to_strings(&existing_ro),
            });
            bwrap_args.push(bwrap_cmd);
            bwrap_args.extend(bwrap_target_args);

            let child = ConfinedChild::spawn(ProcessSpawnRequest {
                command: "/usr/bin/bwrap".to_owned(),
                args: bwrap_args,
                cwd: prepared.cwd,
                env: prepared.env,
                timeout: prepared.request.timeout,
                kill_grace: prepared.request.kill_grace,
                #[cfg(unix)]
                inherited_fds: Vec::new(),
                process_group: prepared.process_group,
            })?;

            #[cfg(unix)]
            let child = {
                let mut child = child;
                if let Some(guard) = forwarders_guard {
                    child.attach_guard(guard);
                }
                child
            };

            Ok(child)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_bwrap_args_match_v025_invariants() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("golden")
            .join("sandbox")
            .join("bwrap-args.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .expect("fixtures/golden/sandbox/bwrap-args.json should exist");
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let cases = doc["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 4);

        let str_list = |v: &serde_json::Value| -> Vec<String> {
            v.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };

        for case in cases {
            let id = case["id"].as_str().unwrap();
            let inp = &case["input"];
            let args = build_linux_bwrap_args(&LinuxBwrapArgsInput {
                online: inp["online"].as_bool().unwrap(),
                cwd: inp["cwd"].as_str().unwrap().to_owned(),
                read_roots: str_list(&inp["readRoots"]),
                writable_dirs: str_list(&inp["writableDirs"]),
                read_only_paths: str_list(&inp["readOnlyPaths"]),
            });
            let expected = str_list(&case["expectedArgs"]);
            assert_eq!(args, expected, "bwrap golden mismatch for case `{id}`");
        }
    }

    #[test]
    fn builds_cadre_helper_relay_args_without_node() {
        let fwd = build_helper_relay_forward_args(
            Path::new("/tmp/cf-abc123"),
            &[4000, 8080],
            "/usr/bin/env",
            &["arg1".to_owned()],
        );
        assert_eq!(
            fwd,
            vec![
                "relay",
                "forward",
                "--socket-dir",
                "/tmp/cf-abc123",
                "--ports",
                "4000,8080",
                "--",
                "/usr/bin/env",
                "arg1"
            ]
        );

        let listen = build_helper_relay_listen_args(
            &["mcp".to_owned(), "health".to_owned()],
            "/bin/sh",
            &["-c".to_owned(), "echo ok".to_owned()],
        );
        assert_eq!(
            listen,
            vec![
                "relay",
                "listen",
                "--names",
                "mcp,health",
                "--",
                "/bin/sh",
                "-c",
                "echo ok"
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_port_forwarder_bridges_unix_socket_to_host_tcp_and_cleans_up() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, UnixStream};

        let host_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_port = host_listener.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            let (mut sock, _) = host_listener.accept().await.unwrap();
            let mut buf = Vec::new();
            sock.read_to_end(&mut buf).await.unwrap();
            let mut resp = b"host:".to_vec();
            resp.extend_from_slice(&buf);
            sock.write_all(&resp).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let socket_dir: PathBuf;
        {
            let forwarders = HostPortForwarderSet::open(&[host_port], None).unwrap();
            socket_dir = forwarders.socket_dir.clone();
            let sock_path = &forwarders.socket_paths[&host_port];
            assert!(sock_path.to_string_lossy().len() <= MAX_UNIX_SOCKET_PATH_BYTES);

            let mut client = UnixStream::connect(sock_path).await.unwrap();
            client.write_all(b"ping").await.unwrap();
            client.shutdown().await.unwrap();

            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"host:ping");
        }

        server_task.await.unwrap();
        assert!(
            !socket_dir.exists(),
            "HostPortForwarderSet::drop must remove owned runtime socket dir"
        );
    }
}
