pub mod appcontainer;
pub mod bwrap;
pub mod docker;
pub mod seatbelt;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::error::{Result, SandboxError};
use crate::path::path_is_within;
use crate::policy::ResolvedFsPolicy;
use crate::process::ConfinedChild;
use crate::scratch::InvocationScratch;
use crate::types::{DriverKind, NetworkMode, SandboxMode, TimeoutPolicy};

/// Fully resolved inputs handed to a confinement driver for process launch.
#[derive(Debug)]
pub struct DriverInvocation {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub fs_policy: ResolvedFsPolicy,
    pub network: NetworkMode,
    pub pipe_stdin: bool,
    pub timeout_policy: TimeoutPolicy,
}

/// Bind mount access mode produced by [`resolve_policy_mounts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PolicyMountMode {
    ReadOnly,
    ReadWrite,
}

/// Deduplicated, precedence-resolved mount plan shared by mount-based drivers (`bwrap`, `docker`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPolicyMounts {
    /// Mounts ordered shallowest-first with policy precedence enforced:
    /// `deny_write_roots > scratch_root / write_roots > read_roots`.
    pub mounts: Vec<(PathBuf, PolicyMountMode)>,
    /// Non-existent `deny_write_roots` inside an effective writable mount that were
    /// skipped rather than mutating the host filesystem.
    pub skipped_nonexistent_denies: Vec<PathBuf>,
}

/// Partitions existing `policy.write_roots` and `scratch_root` into:
/// - `effective_writes`: roots that remain writable (not equal to or within any `deny_write_root`)
/// - `denied_writes`: writable roots downgraded to read-only because they fall within a
///   `deny_write_root`
pub(crate) fn partition_writable_roots(
    policy: &ResolvedFsPolicy,
    scratch_root: &Path,
    path_exists: &impl Fn(&Path) -> bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut effective_writes = Vec::new();
    let mut denied_writes = Vec::new();

    for root in &policy.write_roots {
        if !path_exists(root) {
            continue;
        }
        if policy.is_resolved_write_denied(root) {
            denied_writes.push(root.clone());
        } else {
            effective_writes.push(root.clone());
        }
    }

    if policy.is_resolved_write_denied(scratch_root) {
        if !denied_writes.iter().any(|p| p == scratch_root) {
            denied_writes.push(scratch_root.to_path_buf());
        }
    } else if !effective_writes.iter().any(|p| p == scratch_root) {
        effective_writes.push(scratch_root.to_path_buf());
    }

    (effective_writes, denied_writes)
}

/// Resolves overlapping `read_roots`, `write_roots`, `scratch_root`, and `deny_write_roots`
/// into a deduplicated, shallowest-first bind-mount list enforcing `ResolvedFsPolicy` precedence:
/// - A `write_root` (or `scratch_root`) equal to or nested under any `deny_write_root` is never
///   mounted `ReadWrite`; it is downgraded to `ReadOnly` (or omitted when already covered by an
///   enclosing mounted `deny_write_root`).
/// - A `read_root` nested under an effective `write_root` or `scratch_root` is skipped so a
///   writable subtree is never turned read-only.
/// - Existing `deny_write_roots` nested inside an effective writable mount are overlaid as
///   `ReadOnly`; non-existent ones are reported in `skipped_nonexistent_denies`.
pub(crate) fn resolve_policy_mounts(
    policy: &ResolvedFsPolicy,
    scratch_root: &Path,
    path_exists: &impl Fn(&Path) -> bool,
) -> ResolvedPolicyMounts {
    let (effective_writes, denied_writes) =
        partition_writable_roots(policy, scratch_root, path_exists);

    let mut mounts: BTreeMap<PathBuf, PolicyMountMode> = BTreeMap::new();
    for root in &effective_writes {
        mounts.insert(root.clone(), PolicyMountMode::ReadWrite);
    }

    let mut mounted_denies: Vec<PathBuf> = Vec::new();
    let mut skipped_nonexistent_denies: Vec<PathBuf> = Vec::new();
    for deny in &policy.deny_write_roots {
        let inside_effective_write = effective_writes.iter().any(|w| path_is_within(deny, w));
        if !inside_effective_write {
            continue;
        }
        if path_exists(deny) {
            mounts.insert(deny.clone(), PolicyMountMode::ReadOnly);
            mounted_denies.push(deny.clone());
        } else {
            skipped_nonexistent_denies.push(deny.clone());
        }
    }

    let read_candidates = policy
        .read_roots
        .iter()
        .filter(|r| path_exists(r))
        .chain(denied_writes.iter());
    for root in read_candidates {
        let covered_by_write = effective_writes.iter().any(|w| path_is_within(root, w));
        if covered_by_write {
            let covered_by_mounted_deny = mounted_denies.iter().any(|d| path_is_within(root, d));
            if policy.is_resolved_write_denied(root) && !covered_by_mounted_deny {
                mounts.insert(root.clone(), PolicyMountMode::ReadOnly);
            }
        } else {
            mounts.insert(root.clone(), PolicyMountMode::ReadOnly);
        }
    }

    let mut ordered: Vec<(PathBuf, PolicyMountMode)> = mounts.into_iter().collect();
    ordered.sort_by(|(a, _), (b, _)| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });

    ResolvedPolicyMounts {
        mounts: ordered,
        skipped_nonexistent_denies,
    }
}

/// Resolves which driver will handle a given `SandboxMode` on the current host,
/// verifying that required driver binaries exist when applicable.
pub fn resolve_driver_kind(mode: &SandboxMode) -> Result<DriverKind> {
    match mode {
        SandboxMode::Disabled => Ok(DriverKind::Disabled),
        SandboxMode::Docker(cfg) => {
            if cfg.image.trim().is_empty() {
                return Err(SandboxError::invalid_config(
                    "docker.image must not be empty",
                ));
            }
            let bin = cfg
                .docker_bin
                .as_deref()
                .map_or("docker", |p| p.to_str().unwrap_or("docker"));
            if cfg.docker_bin.as_ref().is_some_and(|p| p.is_file()) || find_in_path(bin).is_some() {
                Ok(DriverKind::Docker)
            } else {
                Err(SandboxError::driver_unavailable(format!(
                    "docker CLI binary not found: {bin}"
                )))
            }
        }
        SandboxMode::Auto => resolve_native_driver_kind(),
    }
}

#[cfg(target_os = "linux")]
fn resolve_native_driver_kind() -> Result<DriverKind> {
    if find_in_path("bwrap").is_some() {
        Ok(DriverKind::Bwrap)
    } else {
        Err(SandboxError::driver_unavailable(
            "bubblewrap (`bwrap`) not found in PATH on Linux",
        ))
    }
}

#[cfg(target_os = "macos")]
fn resolve_native_driver_kind() -> Result<DriverKind> {
    if Path::new("/usr/bin/sandbox-exec").is_file() {
        Ok(DriverKind::Seatbelt)
    } else {
        Err(SandboxError::driver_unavailable(
            "macOS Seatbelt binary `/usr/bin/sandbox-exec` not found",
        ))
    }
}

#[cfg(windows)]
fn resolve_native_driver_kind() -> Result<DriverKind> {
    Ok(DriverKind::AppContainer)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn resolve_native_driver_kind() -> Result<DriverKind> {
    Err(SandboxError::driver_unavailable(
        "no native OS confinement driver is supported on this platform",
    ))
}

/// Dispatches process launch to the active driver.
pub(crate) fn spawn_with_driver(
    mode: &SandboxMode,
    driver_kind: DriverKind,
    invocation: &DriverInvocation,
    scratch: InvocationScratch,
    cancel: CancellationToken,
) -> Result<ConfinedChild> {
    match (driver_kind, mode) {
        (DriverKind::Disabled, _) => {
            tracing::debug!(
                network = ?invocation.network,
                write_roots = invocation.fs_policy.write_roots.len(),
                "spawning direct unconfined child"
            );
            spawn_direct(invocation, scratch, cancel)
        }
        #[cfg(target_os = "linux")]
        (DriverKind::Bwrap, _) => bwrap::spawn_bwrap(invocation, scratch, cancel),
        #[cfg(target_os = "macos")]
        (DriverKind::Seatbelt, _) => seatbelt::spawn_seatbelt(invocation, scratch, cancel),
        #[cfg(windows)]
        (DriverKind::AppContainer, _) => {
            appcontainer::spawn_appcontainer(invocation, scratch, cancel)
        }
        (DriverKind::Docker, SandboxMode::Docker(cfg)) => {
            docker::spawn_docker(cfg, invocation, scratch, cancel)
        }
        _ => Err(SandboxError::driver_unavailable(format!(
            "driver {driver_kind:?} is not supported on this platform"
        ))),
    }
}

/// Direct (unconfined) launch used when `SandboxMode::Disabled` is selected.
///
/// Still enforces scratch isolation, `EnvPolicy`, process-group / Job Object tree
/// termination, cancellation, and three-axis timeouts.
pub(crate) fn spawn_direct(
    invocation: &DriverInvocation,
    scratch: InvocationScratch,
    cancel: CancellationToken,
) -> Result<ConfinedChild> {
    let mut cmd = Command::new(&invocation.command);
    cmd.args(&invocation.args);
    cmd.current_dir(&invocation.cwd);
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

/// Searches host `PATH` (and `PATHEXT` on Windows) for an executable matching `program`.
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    #[cfg(windows)]
    let pathext_opt = Some(pathext.as_str());
    #[cfg(not(windows))]
    let pathext_opt: Option<&str> = None;

    find_in_path_var(program, &path_var, pathext_opt)
}

/// Searches the `PATH` (and `PATHEXT` on Windows) from `env` for an executable matching `program`.
///
/// Honors `extra_path` and `EnvPolicy::Clean` overrides rather than searching the host `PATH`.
pub fn find_in_env_path(program: &str, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        return is_executable_file(path).then(|| path.to_path_buf());
    }

    let path_var = lookup_env(env, "PATH")?;
    #[cfg(windows)]
    let pathext = lookup_env(env, "PATHEXT").or(Some(".COM;.EXE;.BAT;.CMD"));
    #[cfg(not(windows))]
    let pathext: Option<&str> = None;

    find_in_path_var(program, std::ffi::OsStr::new(path_var), pathext)
}

fn find_in_path_var(
    program: &str,
    path_var: &std::ffi::OsStr,
    _pathext: Option<&str>,
) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        return is_executable_file(path).then(|| path.to_path_buf());
    }

    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }

        #[cfg(windows)]
        if let Some(pathext) = _pathext {
            for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let with_ext = dir.join(format!("{program}{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }

    None
}

fn lookup_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    #[cfg(windows)]
    {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
    #[cfg(not(windows))]
    {
        env.get(key).map(String::as_str)
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::remove_tree_force;
    use uuid::Uuid;

    #[test]
    fn find_in_env_path_honors_invocation_path_override() {
        let dir = std::env::temp_dir().join(format!("cadre-env-path-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("cadre-custom-tool");
        std::fs::write(&tool, "#!/bin/sh\necho ok\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let env_with_dir =
            BTreeMap::from([("PATH".to_string(), dir.to_string_lossy().into_owned())]);
        assert_eq!(
            find_in_env_path("cadre-custom-tool", &env_with_dir),
            Some(tool)
        );

        // Missing PATH in clean env returns None rather than falling back to host PATH.
        let empty_env = BTreeMap::new();
        assert_eq!(find_in_env_path("cadre-custom-tool", &empty_env), None);

        let _ = remove_tree_force(&dir);
    }

    #[test]
    fn resolve_policy_mounts_enforces_nested_precedence() {
        use crate::types::FsPolicy;

        let policy = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![PathBuf::from("/data"), PathBuf::from("/workspace/fixtures")],
                write_roots: vec![
                    PathBuf::from("/workspace"),
                    PathBuf::from("/workspace/.git/hooks"),
                    PathBuf::from("/data/out"),
                    PathBuf::from("/locked/sub"),
                ],
                deny_write_roots: vec![
                    PathBuf::from("/workspace/.git"),
                    PathBuf::from("/data/out/secret"),
                    PathBuf::from("/locked"),
                    PathBuf::from("/unrelated-deny"),
                ],
            },
            &[PathBuf::from("/scratch/inv-1/sub")],
        )
        .unwrap();

        let scratch = PathBuf::from("/scratch/inv-1");
        let resolved = resolve_policy_mounts(&policy, &scratch, &|_| true);

        assert_eq!(resolved.skipped_nonexistent_denies, Vec::<PathBuf>::new());
        assert_eq!(
            resolved.mounts,
            vec![
                (PathBuf::from("/data"), PolicyMountMode::ReadOnly),
                (PathBuf::from("/workspace"), PolicyMountMode::ReadWrite),
                (PathBuf::from("/data/out"), PolicyMountMode::ReadWrite),
                (PathBuf::from("/locked/sub"), PolicyMountMode::ReadOnly),
                (PathBuf::from("/scratch/inv-1"), PolicyMountMode::ReadWrite),
                (PathBuf::from("/workspace/.git"), PolicyMountMode::ReadOnly),
                (PathBuf::from("/data/out/secret"), PolicyMountMode::ReadOnly),
            ]
        );
    }
}
