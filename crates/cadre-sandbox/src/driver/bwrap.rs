use std::ffi::OsString;
use std::path::Path;

#[cfg(target_os = "linux")]
use tokio::process::Command;
#[cfg(target_os = "linux")]
use tokio_util::sync::CancellationToken;

use crate::driver::DriverInvocation;
use crate::error::Result;
#[cfg(target_os = "linux")]
use crate::process::ConfinedChild;
#[cfg(target_os = "linux")]
use crate::scratch::InvocationScratch;
use crate::types::NetworkMode;

/// OS runtime library and configuration paths required to launch POSIX executables
/// inside a minimal Linux mount namespace. User homes and toolchains are never included.
const LINUX_OS_RO_BIND_PATHS: &[&str] = &[
    "/usr",
    "/lib",
    "/lib64",
    "/lib32",
    "/bin",
    "/sbin",
    "/etc/alternatives",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/nsswitch.conf",
    "/etc/passwd",
    "/etc/group",
    "/etc/localtime",
];

/// Additional read-only host resolver/network files exposed only when `NetworkMode::Online`.
const LINUX_NET_RO_BIND_PATHS: &[&str] = &[
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/services",
    "/etc/protocols",
    "/run/systemd/resolve",
];

/// Constructs the exact `bwrap` argument vector for `invocation`.
///
/// Compiled on all platforms so argument generation and layering invariants are
/// unit-tested everywhere.
pub fn build_bwrap_args(
    invocation: &DriverInvocation,
    scratch_root: &Path,
    path_exists: impl Fn(&Path) -> bool,
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = Vec::with_capacity(64);

    // Namespace isolation & lifecycle guarantees.
    args.push("--unshare-pid".into());
    args.push("--unshare-ipc".into());
    args.push("--unshare-uts".into());
    args.push("--unshare-cgroup".into());
    args.push("--die-with-parent".into());

    if invocation.network == NetworkMode::None {
        args.push("--unshare-net".into());
    }

    // Minimal virtual filesystems; isolated /tmp hides host /tmp.
    args.push("--proc".into());
    args.push("/proc".into());
    args.push("--dev".into());
    args.push("/dev".into());
    args.push("--tmpfs".into());
    args.push("/tmp".into());

    // Driver-internal OS runtime read-only binds.
    for raw in LINUX_OS_RO_BIND_PATHS {
        let p = Path::new(raw);
        if path_exists(p) {
            push_bind(&mut args, "--ro-bind", p);
        }
    }
    if invocation.network == NetworkMode::Online {
        for raw in LINUX_NET_RO_BIND_PATHS {
            let p = Path::new(raw);
            if path_exists(p) {
                push_bind(&mut args, "--ro-bind", p);
            }
        }
    }

    // Explicit read-only roots (shallowest-first).
    for root in &invocation.fs_policy.read_roots {
        if path_exists(root) {
            push_bind(&mut args, "--ro-bind", root);
        }
    }

    // Explicit read-write roots (overrides any enclosing read-only root).
    for root in &invocation.fs_policy.write_roots {
        if path_exists(root) {
            push_bind(&mut args, "--bind", root);
        }
    }

    // Per-invocation scratch root (always read-write, even if nested under /tmp).
    push_bind(&mut args, "--bind", scratch_root);

    // Deny-write overlays applied last so they strictly override enclosing write_roots.
    for deny in &invocation.fs_policy.deny_write_roots {
        if path_exists(deny) {
            push_bind(&mut args, "--ro-bind", deny);
        } else {
            // For a non-existent path inside a writable root, mount an empty read-only
            // tmpfs so writes fail with EROFS without touching the host.
            args.push("--tmpfs".into());
            args.push(deny.as_os_str().to_os_string());
            args.push("--remount-ro".into());
            args.push(deny.as_os_str().to_os_string());
        }
    }

    // Working directory.
    args.push("--chdir".into());
    args.push(invocation.cwd.as_os_str().to_os_string());

    // Exact environment via --clearenv + --setenv.
    args.push("--clearenv".into());
    for (k, v) in &invocation.env {
        args.push("--setenv".into());
        args.push(k.into());
        args.push(v.into());
    }

    // Command separator and target invocation.
    args.push("--".into());
    args.push(invocation.command.clone().into());
    for arg in &invocation.args {
        args.push(arg.into());
    }

    Ok(args)
}

fn push_bind(args: &mut Vec<OsString>, flag: &str, path: &Path) {
    args.push(flag.into());
    args.push(path.as_os_str().to_os_string());
    args.push(path.as_os_str().to_os_string());
}

#[cfg(target_os = "linux")]
pub(crate) fn spawn_bwrap(
    invocation: &DriverInvocation,
    scratch: InvocationScratch,
    cancel: CancellationToken,
) -> Result<ConfinedChild> {
    let bwrap_args = build_bwrap_args(invocation, scratch.root(), Path::exists)?;

    let mut cmd = Command::new("bwrap");
    cmd.args(bwrap_args);
    cmd.env_clear();

    ConfinedChild::spawn_tokio_command(
        &mut cmd,
        invocation.pipe_stdin,
        scratch,
        None,
        cancel,
        invocation.timeout_policy,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;
    use crate::policy::ResolvedFsPolicy;
    use crate::types::TimeoutPolicy;

    fn sample_invocation(network: NetworkMode) -> DriverInvocation {
        DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo ok".to_string()],
            cwd: PathBuf::from("/workspace"),
            env: BTreeMap::from([("HOME".to_string(), "/tmp/cadre/inv-1/home".to_string())]),
            fs_policy: ResolvedFsPolicy {
                read_roots: vec![PathBuf::from("/data"), PathBuf::from("/workspace")],
                write_roots: vec![PathBuf::from("/workspace")],
                deny_write_roots: vec![
                    PathBuf::from("/workspace/.git"),
                    PathBuf::from("/workspace/new-locked"),
                ],
            },
            network,
            pipe_stdin: false,
            timeout_policy: TimeoutPolicy::default(),
        }
    }

    #[test]
    fn bwrap_args_enforce_namespaces_network_and_deny_write_layering() {
        let inv = sample_invocation(NetworkMode::None);
        let scratch = PathBuf::from("/tmp/cadre/inv-1");
        let args =
            build_bwrap_args(&inv, &scratch, |p| p != Path::new("/workspace/new-locked")).unwrap();
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(strs.contains(&"--unshare-pid".to_string()));
        assert!(strs.contains(&"--unshare-ipc".to_string()));
        assert!(strs.contains(&"--unshare-uts".to_string()));
        assert!(strs.contains(&"--unshare-cgroup".to_string()));
        assert!(strs.contains(&"--die-with-parent".to_string()));
        assert!(strs.contains(&"--unshare-net".to_string()));
        assert!(!strs.contains(&"/etc/resolv.conf".to_string()));

        // Existing deny_write_root must appear AFTER its parent write_root as --ro-bind.
        let write_pos = strs
            .windows(3)
            .position(|w| w == ["--bind", "/workspace", "/workspace"])
            .expect("write_root bind");
        let deny_existing_pos = strs
            .windows(3)
            .position(|w| w == ["--ro-bind", "/workspace/.git", "/workspace/.git"])
            .expect("existing deny_write ro-bind");
        assert!(deny_existing_pos > write_pos);

        // Non-existent deny_write_root gets a read-only tmpfs overlay.
        assert!(strs.windows(4).any(|w| w
            == [
                "--tmpfs",
                "/workspace/new-locked",
                "--remount-ro",
                "/workspace/new-locked"
            ]));

        // Clean environment forwarding.
        assert!(strs.contains(&"--clearenv".to_string()));
        assert!(
            strs.windows(3)
                .any(|w| w == ["--setenv", "HOME", "/tmp/cadre/inv-1/home"])
        );
    }

    #[test]
    fn bwrap_online_mode_omits_unshare_net_and_binds_resolv_conf() {
        let inv = sample_invocation(NetworkMode::Online);
        let scratch = PathBuf::from("/tmp/cadre/inv-1");
        let args = build_bwrap_args(&inv, &scratch, |_| true).unwrap();
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(!strs.contains(&"--unshare-net".to_string()));
        assert!(
            strs.windows(3)
                .any(|w| w == ["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf"])
        );
    }
}
