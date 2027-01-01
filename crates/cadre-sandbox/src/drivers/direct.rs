//! Explicit unconfined host execution driver (`SandboxMode::Disabled`).
//!
//! Shares identical [`ConfinedChild`], process-group / Windows Job Object teardown,
//! VS Code env stripping, and 3-axis monotonic timeouts without OS confinement.

use std::collections::BTreeMap;

use crate::drivers::{BoxFuture, PreparedSpawn, SandboxDriver, prepend_path_entries};
use crate::error::SandboxError;
use crate::process::{ConfinedChild, ProcessSpawnRequest};
use crate::scratch::strip_vscode_env;
use crate::types::{SandboxCapabilities, SandboxMechanism};

/// Unconfined host execution driver.
#[derive(Debug, Default, Clone, Copy)]
pub struct DirectDriver;

impl DirectDriver {
    /// Create a new [`DirectDriver`].
    pub const fn new() -> Self {
        Self
    }
}

impl SandboxDriver for DirectDriver {
    fn mechanism(&self) -> SandboxMechanism {
        SandboxMechanism::Direct
    }

    fn confined(&self) -> bool {
        false
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            loopback: true,
            forward_host_ports: true,
            loopback_listeners: false,
        }
    }

    fn check_available(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async { Ok(()) })
    }

    fn spawn(&self, prepared: PreparedSpawn) -> BoxFuture<'_, Result<ConfinedChild, SandboxError>> {
        Box::pin(async move {
            if !prepared.listeners.is_empty() {
                return Err(SandboxError::DriverUnavailable(
                    "Loopback listener handoff requires OS confinement".to_owned(),
                ));
            }

            let mut env: BTreeMap<String, String> = strip_vscode_env(std::env::vars().collect());
            if !prepared.extra_path.is_empty() {
                let merged =
                    prepend_path_entries(env.get("PATH").map(String::as_str), &prepared.extra_path);
                env.insert("PATH".to_owned(), merged);
            }
            for (k, v) in &prepared.env {
                env.insert(k.clone(), v.clone());
            }
            for (k, v) in &prepared.request.env {
                match v {
                    Some(val) => {
                        env.insert(k.clone(), val.clone());
                    }
                    None => {
                        env.remove(k);
                    }
                }
            }
            env.remove("NODE_V8_COVERAGE");

            ConfinedChild::spawn(ProcessSpawnRequest {
                command: prepared.target_command,
                args: prepared.target_args,
                cwd: prepared.cwd,
                env,
                timeout: prepared.request.timeout,
                kill_grace: prepared.request.kill_grace,
                #[cfg(unix)]
                inherited_fds: Vec::new(),
                process_group: prepared.process_group,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ResolvedFsPolicy;
    use crate::process::OutputCaptureOptions;
    use crate::types::{LoopbackListener, SpawnRequest};

    fn empty_resolved_fs() -> ResolvedFsPolicy {
        ResolvedFsPolicy {
            read_roots: Vec::new(),
            explicit_read_roots: Vec::new(),
            writable_dirs: Vec::new(),
            requested_writable: Vec::new(),
            read_only_paths: Vec::new(),
            strict_deny_write_roots: Vec::new(),
            default_deny_parent_roots: Vec::new(),
        }
    }

    #[tokio::test]
    async fn direct_driver_executes_command_and_rejects_loopback_listeners() {
        let driver = DirectDriver::new();
        driver.check_available().await.unwrap();
        assert!(!driver.confined());
        assert_eq!(driver.mechanism(), SandboxMechanism::Direct);

        let cwd = std::env::temp_dir();
        let (target_command, target_args) = if cfg!(windows) {
            (
                "cmd.exe".to_owned(),
                vec![
                    "/d".to_owned(),
                    "/c".to_owned(),
                    "echo %CADRE_DIRECT_TEST%".to_owned(),
                ],
            )
        } else {
            (
                "/bin/sh".to_owned(),
                vec![
                    "-c".to_owned(),
                    "printf '%s' \"$CADRE_DIRECT_TEST\"".to_owned(),
                ],
            )
        };
        let child = driver
            .spawn(PreparedSpawn {
                request: SpawnRequest::new(&target_command, &cwd)
                    .env_var("CADRE_DIRECT_TEST", "yes"),
                cwd: cwd.clone(),
                target_command: target_command.clone(),
                target_args,
                fs: empty_resolved_fs(),
                env: BTreeMap::new(),
                extra_path: Vec::new(),
                invocation_dir: None,
                scratch_dir: None,
                home_dir: None,
                allowed_loopback_ports: Vec::new(),
                allow_local_loopback: false,
                forward_host_ports: Vec::new(),
                unix_socket_dir: None,
                listeners: Vec::new(),
                helper_path: None,
                process_group: None,
            })
            .await
            .unwrap();
        let res = child
            .wait_with_output(OutputCaptureOptions::default())
            .await
            .unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout.trim(), "yes");

        let err = driver
            .spawn(PreparedSpawn {
                request: SpawnRequest::new(&target_command, &cwd),
                cwd,
                target_command,
                target_args: vec!["-c".to_owned(), "echo hi".to_owned()],
                fs: empty_resolved_fs(),
                env: BTreeMap::new(),
                extra_path: Vec::new(),
                invocation_dir: None,
                scratch_dir: None,
                home_dir: None,
                allowed_loopback_ports: Vec::new(),
                allow_local_loopback: false,
                forward_host_ports: Vec::new(),
                unix_socket_dir: None,
                listeners: vec![LoopbackListener::new("svc")],
                helper_path: None,
                process_group: None,
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SANDBOX_DRIVER_UNAVAILABLE");
    }
}
