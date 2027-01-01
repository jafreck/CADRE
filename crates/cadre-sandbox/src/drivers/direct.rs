//! Explicit unconfined host execution driver (`SandboxMode::Disabled`).
//!
//! Shares identical [`ConfinedChild`], process-group / Windows Job Object teardown,
//! VS Code env stripping, and 3-axis monotonic timeouts without OS confinement.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::drivers::{BoxFuture, PreparedSpawn, SandboxDriver, prepend_path_entries};
use crate::error::SandboxError;
use crate::process::{ConfinedChild, ProcessSpawnRequest};
use crate::scratch::{
    env_get_with_case, env_remove_with_case, env_set_with_case, strip_vscode_env_with_case,
};
use crate::types::{SandboxCapabilities, SandboxMechanism};

fn build_direct_env(
    host_env: BTreeMap<String, String>,
    extra_path: &[PathBuf],
    preset_env: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, Option<String>>,
    case_insensitive: bool,
) -> BTreeMap<String, String> {
    let mut env = strip_vscode_env_with_case(host_env, case_insensitive);
    if !extra_path.is_empty() {
        let merged = prepend_path_entries(
            env_get_with_case(&env, "PATH", case_insensitive),
            extra_path,
        );
        env_set_with_case(&mut env, "PATH".to_owned(), merged, case_insensitive);
    }
    for (k, v) in preset_env {
        env_set_with_case(&mut env, k.clone(), v.clone(), case_insensitive);
    }
    for (k, v) in overrides {
        match v {
            Some(val) => {
                env_set_with_case(&mut env, k.clone(), val.clone(), case_insensitive);
            }
            None => {
                env_remove_with_case(&mut env, k, case_insensitive);
            }
        }
    }
    env_remove_with_case(&mut env, "NODE_V8_COVERAGE", case_insensitive);
    env
}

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

            let env = build_direct_env(
                std::env::vars().collect(),
                &prepared.extra_path,
                &prepared.env,
                &prepared.request.env,
                cfg!(windows),
            );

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

    #[test]
    fn direct_env_case_insensitive_preserves_extra_path_and_avoids_duplicate_keys() {
        let existing_dir = PathBuf::from("/existing/bin");
        let extra_dir = PathBuf::from("/extra/tool/bin");
        let existing_path = std::env::join_paths([&existing_dir])
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let host_env = BTreeMap::from([
            ("Path".to_owned(), existing_path.clone()),
            ("vscode_ipc_hook".to_owned(), "1".to_owned()),
            ("Node_V8_Coverage".to_owned(), "/tmp/cov".to_owned()),
            (
                "ComSpec".to_owned(),
                "C:\\Windows\\System32\\cmd.exe".to_owned(),
            ),
            ("KeepMe".to_owned(), "orig".to_owned()),
        ]);
        let preset_env = BTreeMap::from([
            ("KEEPME".to_owned(), "preset".to_owned()),
            ("Preset_Only".to_owned(), "yes".to_owned()),
        ]);
        let overrides = BTreeMap::from([
            ("keepme".to_owned(), Some("override".to_owned())),
            ("comspec".to_owned(), None),
        ]);

        // 1. `Path` + `extra_path` merges extra_path ahead of existing Path with no duplicate keys.
        let merged = build_direct_env(
            host_env.clone(),
            std::slice::from_ref(&extra_dir),
            &preset_env,
            &overrides,
            true,
        );
        let path_keys: Vec<&String> = merged
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(path_keys, vec!["PATH"]);
        let path_parts: Vec<PathBuf> = std::env::split_paths(merged.get("PATH").unwrap()).collect();
        assert_eq!(path_parts, vec![extra_dir.clone(), existing_dir]);
        assert!(env_get_with_case(&merged, "VSCODE_IPC_HOOK", true).is_none());
        assert!(env_get_with_case(&merged, "NODE_V8_COVERAGE", true).is_none());
        assert!(env_get_with_case(&merged, "ComSpec", true).is_none());
        let keep_keys: Vec<&String> = merged
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("KEEPME"))
            .collect();
        assert_eq!(keep_keys, vec!["keepme"]);
        assert_eq!(merged.get("keepme").map(String::as_str), Some("override"));
        assert_eq!(env_get_with_case(&merged, "PRESET_ONLY", true), Some("yes"));

        // 2. Explicit `Path` override replaces merged `PATH` without duplicates.
        let overridden_path = build_direct_env(
            host_env.clone(),
            std::slice::from_ref(&extra_dir),
            &BTreeMap::new(),
            &BTreeMap::from([("Path".to_owned(), Some("/only/here".to_owned()))]),
            true,
        );
        let overridden_keys: Vec<&String> = overridden_path
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(overridden_keys, vec!["Path"]);
        assert_eq!(
            overridden_path.get("Path").map(String::as_str),
            Some("/only/here")
        );

        // 3. Explicit `path` unset removes `PATH` completely even when host had `Path` + `extra_path`.
        let unset_path = build_direct_env(
            host_env,
            std::slice::from_ref(&extra_dir),
            &BTreeMap::new(),
            &BTreeMap::from([("path".to_owned(), None)]),
            true,
        );
        assert!(
            !unset_path.keys().any(|k| k.eq_ignore_ascii_case("PATH")),
            "expected no PATH-equivalent keys after case-insensitive unset: {unset_path:?}"
        );
    }
}
