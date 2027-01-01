pub mod appcontainer;
pub mod bwrap;
pub mod docker;
pub mod seatbelt;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::error::{Result, SandboxError};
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

/// Searches `PATH` (and `PATHEXT` on Windows) for an executable matching `program`.
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        return is_executable_file(path).then(|| path.to_path_buf());
    }

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }

        #[cfg(windows)]
        {
            let pathext =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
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

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}
