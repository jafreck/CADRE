use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use tokio::process::Command;
#[cfg(target_os = "linux")]
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::driver::DriverInvocation;
#[cfg(target_os = "linux")]
use crate::driver::find_in_path;
use crate::error::Result;
use crate::path::path_is_within;
#[cfg(target_os = "linux")]
use crate::process::ConfinedChild;
#[cfg(target_os = "linux")]
use crate::scratch::InvocationScratch;
use crate::types::NetworkMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindMode {
    ReadOnly,
    ReadWrite,
}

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

    // Deduplicate policy mounts by exact destination with precedence:
    // deny_write_roots > scratch_root > write_roots > read_roots, emitted shallowest-first.
    let mut policy_mounts: BTreeMap<PathBuf, BindMode> = BTreeMap::new();
    for root in &invocation.fs_policy.read_roots {
        if path_exists(root) {
            policy_mounts.insert(root.clone(), BindMode::ReadOnly);
        }
    }
    for root in &invocation.fs_policy.write_roots {
        if path_exists(root) {
            policy_mounts.insert(root.clone(), BindMode::ReadWrite);
        }
    }
    policy_mounts.insert(scratch_root.to_path_buf(), BindMode::ReadWrite);

    for deny in &invocation.fs_policy.deny_write_roots {
        if path_exists(deny) {
            policy_mounts.insert(deny.clone(), BindMode::ReadOnly);
        } else if invocation
            .fs_policy
            .write_roots
            .iter()
            .any(|w| path_is_within(deny, w))
        {
            // Mounting a tmpfs on a non-existent path inside a host bind mount causes bwrap
            // to `mkdir` on the host (mutating the workspace) and fails with EROFS on ro parents.
            warn!(
                path = %deny.display(),
                "skipping non-existent deny_write_root in bwrap to avoid mutating host filesystem"
            );
        }
    }

    let mut ordered_mounts: Vec<(PathBuf, BindMode)> = policy_mounts.into_iter().collect();
    ordered_mounts.sort_by(|(a, _), (b, _)| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    for (path, mode) in ordered_mounts {
        let flag = match mode {
            BindMode::ReadOnly => "--ro-bind",
            BindMode::ReadWrite => "--bind",
        };
        push_bind(&mut args, flag, &path);
    }

    // Working directory.
    args.push("--chdir".into());
    args.push(invocation.cwd.as_os_str().to_os_string());

    // Environment is passed privately via the child process's `environ` (mode 0400)
    // in `spawn_bwrap` rather than via `--setenv` on `argv` (/proc/<pid>/cmdline).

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
    let bwrap_bin = find_in_path("bwrap").unwrap_or_else(|| PathBuf::from("bwrap"));

    let mut cmd = Command::new(bwrap_bin);
    cmd.args(bwrap_args);
    cmd.env_clear();
    cmd.envs(&invocation.env);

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
    use crate::types::{FsPolicy, TimeoutPolicy};

    fn sample_invocation(network: NetworkMode) -> DriverInvocation {
        let fs_policy = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![PathBuf::from("/data")],
                write_roots: vec![PathBuf::from("/workspace")],
                deny_write_roots: vec![
                    PathBuf::from("/workspace/.git"),
                    PathBuf::from("/workspace/new-locked"),
                    PathBuf::from("/data/missing-ro"),
                ],
            },
            &[],
        )
        .unwrap();
        DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo ok".to_string()],
            cwd: PathBuf::from("/workspace"),
            env: BTreeMap::from([
                ("HOME".to_string(), "/tmp/cadre/inv-1/home".to_string()),
                ("API_SECRET".to_string(), "super-secret-value".to_string()),
            ]),
            fs_policy,
            network,
            pipe_stdin: false,
            timeout_policy: TimeoutPolicy::default(),
        }
    }

    #[test]
    fn bwrap_args_enforce_namespaces_network_dedup_mounts_and_no_env_in_argv() {
        let inv = sample_invocation(NetworkMode::None);
        let scratch = PathBuf::from("/tmp/cadre/inv-1");
        let args = build_bwrap_args(&inv, &scratch, |p| {
            p != Path::new("/workspace/new-locked") && p != Path::new("/data/missing-ro")
        })
        .unwrap();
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

        // `/workspace` is in both read_roots and write_roots after resolve(); must ONLY be --bind once.
        assert!(
            !strs
                .windows(3)
                .any(|w| w == ["--ro-bind", "/workspace", "/workspace"]),
            "write_root must not be redundantly --ro-bind mounted: {strs:?}"
        );
        let write_pos = strs
            .windows(3)
            .position(|w| w == ["--bind", "/workspace", "/workspace"])
            .expect("write_root bind");
        let deny_existing_pos = strs
            .windows(3)
            .position(|w| w == ["--ro-bind", "/workspace/.git", "/workspace/.git"])
            .expect("existing deny_write ro-bind");
        assert!(deny_existing_pos > write_pos);

        // Non-existent deny_write_roots must NOT emit --tmpfs/--remount-ro (would mkdir on host / EROFS).
        assert!(!strs.contains(&"/workspace/new-locked".to_string()));
        assert!(!strs.contains(&"/data/missing-ro".to_string()));
        assert!(!strs.contains(&"--remount-ro".to_string()));

        // Environment variables and secrets must NEVER appear in bwrap argv.
        assert!(!strs.contains(&"--clearenv".to_string()));
        assert!(!strs.contains(&"--setenv".to_string()));
        assert!(
            !strs.iter().any(|s| s.contains("super-secret-value")),
            "secret leaked into bwrap argv: {strs:?}"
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
