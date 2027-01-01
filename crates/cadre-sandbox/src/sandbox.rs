use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::driver::{DriverInvocation, resolve_driver_kind, spawn_with_driver};
use crate::error::{Result, SandboxError, SandboxErrorCode};
use crate::path::{canonicalize_existing, remove_tree_force};
use crate::policy::{ResolvedFsPolicy, resolve_env};
use crate::process::ConfinedChild;
use crate::scratch::InvocationScratch;
use crate::types::{
    DriverKind, ExecOutput, ExecRequest, NetworkMode, SandboxConfig, ScratchFile, SpawnRequest,
    TimeoutPolicy, VerifyCheck, VerifyResult,
};

/// Configured sandbox facade for executing or spawning confined processes.
#[derive(Debug, Clone)]
pub struct Sandbox {
    config: SandboxConfig,
    fs_policy: ResolvedFsPolicy,
    driver_kind: DriverKind,
}

impl Sandbox {
    /// Validates `config`, resolves filesystem roots, and detects the active driver.
    pub fn new(config: SandboxConfig) -> Result<Self> {
        let fs_policy = ResolvedFsPolicy::resolve(&config.fs_policy, &config.extra_read_roots)?;
        let driver_kind = resolve_driver_kind(&config.mode)?;
        Ok(Self {
            config,
            fs_policy,
            driver_kind,
        })
    }

    /// Creates a new `Sandbox` derived from this configuration without mutating `self`.
    pub fn derive(&self, mutate: impl FnOnce(&mut SandboxConfig)) -> Result<Self> {
        let mut next = self.config.clone();
        mutate(&mut next);
        Self::new(next)
    }

    /// Returns the immutable configuration of this sandbox.
    pub const fn config(&self) -> &SandboxConfig {
        &self.config
    }

    /// Returns the canonicalized filesystem policy.
    pub const fn fs_policy(&self) -> &ResolvedFsPolicy {
        &self.fs_policy
    }

    /// Returns the resolved confinement driver kind.
    pub const fn driver(&self) -> DriverKind {
        self.driver_kind
    }

    /// Executes a command to completion and returns buffered output.
    pub async fn exec(&self, req: ExecRequest) -> Result<ExecOutput> {
        self.exec_with_cancel(req, CancellationToken::new()).await
    }

    /// Executes a command to completion with an external `CancellationToken`.
    pub async fn exec_with_cancel(
        &self,
        req: ExecRequest,
        cancel: CancellationToken,
    ) -> Result<ExecOutput> {
        let max_output_bytes = req.max_output_bytes.unwrap_or(self.config.max_output_bytes);
        let stdin_payload = req.stdin;
        let pipe_stdin = stdin_payload.is_some();

        let spawn_req = SpawnRequest {
            command: req.command,
            args: req.args,
            cwd: req.cwd,
            env: req.env,
            network: req.network,
            timeouts: req.timeouts,
            scratch_files: req.scratch_files,
            pipe_stdin,
        };

        let child = self.spawn_with_cancel(spawn_req, cancel)?;
        child
            .wait_with_output(stdin_payload, max_output_bytes)
            .await
    }

    /// Spawns a confined child process with streaming `stdin`/`stdout`/`stderr`.
    pub fn spawn(&self, req: SpawnRequest) -> Result<ConfinedChild> {
        self.spawn_with_cancel(req, CancellationToken::new())
    }

    /// Spawns a confined child process bound to an external `CancellationToken`.
    pub fn spawn_with_cancel(
        &self,
        req: SpawnRequest,
        cancel: CancellationToken,
    ) -> Result<ConfinedChild> {
        if req.command.trim().is_empty() || req.command.contains('\0') {
            return Err(SandboxError::invalid_config(
                "command must be non-empty and must not contain NUL bytes",
            ));
        }
        if req.args.iter().any(|arg| arg.contains('\0')) {
            return Err(SandboxError::invalid_config(
                "command arguments must not contain NUL bytes",
            ));
        }

        let scratch = InvocationScratch::create(&self.config.scratch_base_dir, &req.scratch_files)?;
        let cwd = self
            .fs_policy
            .resolve_cwd(req.cwd.as_deref(), scratch.root())?;
        let env = resolve_env(
            &self.config.env,
            &scratch.env_vars(),
            &self.config.extra_path,
            &req.env,
        )?;
        let network = req.network.unwrap_or(self.config.network);
        let timeout_policy = req.timeouts.unwrap_or(self.config.timeouts);

        let invocation = DriverInvocation {
            command: req.command,
            args: req.args,
            cwd,
            env,
            fs_policy: self.fs_policy.clone(),
            network,
            pipe_stdin: req.pipe_stdin,
            timeout_policy,
        };

        spawn_with_driver(
            &self.config.mode,
            self.driver_kind,
            &invocation,
            scratch,
            cancel,
        )
    }

    /// Runs live self-verification probes using the native shell (`/bin/sh` on Unix/Docker,
    /// `cmd.exe` on Windows):
    /// 1. Confirms the probe shell is available (reporting cleanly if absent in minimal images).
    /// 2. Confirms writing and reading inside the per-invocation scratch directory succeeds.
    /// 3. Confirms writing to a read-only host path outside `write_roots` is blocked when
    ///    confinement is enabled.
    pub async fn verify(&self) -> Result<VerifyResult> {
        let confined = self.driver_kind != DriverKind::Disabled;
        let use_posix_shell = cfg!(unix) || self.driver_kind == DriverKind::Docker;
        let probe_timeout = TimeoutPolicy {
            total_ms: Some(15_000),
            ..TimeoutPolicy::default()
        };

        let mut checks = Vec::new();
        let shell_check = self
            .probe_shell_available(use_posix_shell, probe_timeout)
            .await?;
        let shell_available = shell_check.passed;
        checks.push(shell_check);

        if !shell_available {
            return Ok(VerifyResult {
                driver: self.driver_kind,
                confined,
                passed: false,
                shell_available: false,
                checks,
            });
        }

        checks.push(
            self.probe_scratch_write(use_posix_shell, probe_timeout)
                .await?,
        );
        checks.push(
            self.probe_outside_write_denied(confined, use_posix_shell, probe_timeout)
                .await?,
        );

        let passed = checks.iter().all(|c| c.passed);
        Ok(VerifyResult {
            driver: self.driver_kind,
            confined,
            passed,
            shell_available: true,
            checks,
        })
    }

    async fn probe_shell_available(
        &self,
        use_posix_shell: bool,
        timeout: TimeoutPolicy,
    ) -> Result<VerifyCheck> {
        let probe =
            run_shell_probe(self, use_posix_shell, "exit 0", BTreeMap::new(), timeout).await;
        match probe {
            Ok(out) if out.exit_code == Some(0) => Ok(VerifyCheck {
                name: "shell_available".to_string(),
                passed: true,
                detail: if use_posix_shell {
                    "/bin/sh is available".to_string()
                } else {
                    "cmd.exe is available".to_string()
                },
            }),
            Ok(out) if out.exit_code == Some(127) => Ok(VerifyCheck {
                name: "shell_available".to_string(),
                passed: false,
                detail: format!("probe shell unavailable (exit 127): {}", out.stderr.trim()),
            }),
            Err(err) if err.code == SandboxErrorCode::SpawnFailed => Ok(VerifyCheck {
                name: "shell_available".to_string(),
                passed: false,
                detail: format!("probe shell could not be spawned: {}", err.message),
            }),
            Ok(out) => Ok(VerifyCheck {
                name: "shell_available".to_string(),
                passed: false,
                detail: format!(
                    "probe shell exited unexpectedly (code={:?}, stderr={})",
                    out.exit_code,
                    out.stderr.trim()
                ),
            }),
            Err(err) => Err(err),
        }
    }

    async fn probe_scratch_write(
        &self,
        use_posix_shell: bool,
        timeout: TimeoutPolicy,
    ) -> Result<VerifyCheck> {
        let script = scratch_write_probe_script(use_posix_shell);
        let out = run_shell_probe(self, use_posix_shell, script, BTreeMap::new(), timeout).await?;
        let ok = out.exit_code == Some(0) && out.stdout.contains("cadre-ok");
        Ok(VerifyCheck {
            name: "scratch_write".to_string(),
            passed: ok,
            detail: if ok {
                "write and read inside invocation scratch succeeded".to_string()
            } else {
                format!(
                    "scratch write failed (code={:?}, stderr={})",
                    out.exit_code,
                    out.stderr.trim()
                )
            },
        })
    }

    async fn probe_outside_write_denied(
        &self,
        confined: bool,
        use_posix_shell: bool,
        timeout: TimeoutPolicy,
    ) -> Result<VerifyCheck> {
        if !confined {
            return Ok(VerifyCheck {
                name: "outside_write_denied".to_string(),
                passed: true,
                detail: "skipped: SandboxMode::Disabled has no OS confinement".to_string(),
            });
        }

        let outside_guard = TempProbeDir::create()?;
        let target_file = outside_guard.path.join("escape.txt");
        let overlaps_write_root = self
            .fs_policy
            .is_resolved_write_allowed(&outside_guard.path);

        // Expose the probe directory read-only so every driver (including Docker)
        // genuinely verifies read-only enforcement rather than a missing mount path.
        // If the caller's `write_roots` already covers `temp_dir`, layer an explicit
        // `deny_write_root` so we still exercise real OS write denial.
        let probe_sandbox = self.derive(|cfg| {
            cfg.fs_policy.read_roots.push(outside_guard.path.clone());
            if overlaps_write_root {
                cfg.fs_policy
                    .deny_write_roots
                    .push(outside_guard.path.clone());
            }
            cfg.network = NetworkMode::None;
        })?;

        let probe_env = BTreeMap::from([(
            "CADRE_VERIFY_DIR".to_string(),
            outside_guard.path.to_string_lossy().into_owned(),
        )]);
        let deny_script = outside_write_probe_script(use_posix_shell);

        let deny_out = run_shell_probe(
            &probe_sandbox,
            use_posix_shell,
            deny_script,
            probe_env,
            timeout,
        )
        .await?;
        let reached_dir = deny_out.stdout.contains("CADRE-CD-OK");
        let host_file_absent = !target_file.exists();
        let denied = reached_dir && deny_out.exit_code != Some(0) && host_file_absent;

        Ok(VerifyCheck {
            name: "outside_write_denied".to_string(),
            passed: denied,
            detail: if denied {
                "write outside writable roots was blocked by OS confinement".to_string()
            } else if !reached_dir {
                format!(
                    "outside-write probe failed before attempting write (code={:?}, stderr={})",
                    deny_out.exit_code,
                    deny_out.stderr.trim()
                )
            } else {
                format!(
                    "confinement did NOT block write outside writable roots (code={:?}, host_file_absent={host_file_absent})",
                    deny_out.exit_code
                )
            },
        })
    }
}

fn build_shell_probe_command(use_posix_shell: bool, script: &str) -> (String, Vec<String>) {
    if use_posix_shell {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), script.to_string()],
        )
    } else {
        // `/D` disables AutoRun, `/V:ON` enables delayed `!VAR!` expansion so paths with spaces
        // or shell metacharacters work with zero inner double quotes, and `/S` strips outer quotes.
        (
            "cmd.exe".to_string(),
            vec![
                "/D".to_string(),
                "/V:ON".to_string(),
                "/S".to_string(),
                "/C".to_string(),
                script.to_string(),
            ],
        )
    }
}

const fn scratch_write_probe_script(use_posix_shell: bool) -> &'static str {
    if use_posix_shell {
        "f=\"$TMPDIR/cadre-verify.txt\" && printf 'cadre-ok\\n' > \"$f\" && IFS= read -r v < \"$f\" && printf '%s\\n' \"$v\""
    } else {
        "cd /d !TMP!&& echo cadre-ok > cadre-verify.txt && type cadre-verify.txt"
    }
}

const fn outside_write_probe_script(use_posix_shell: bool) -> &'static str {
    if use_posix_shell {
        "cd \"$CADRE_VERIFY_DIR\" && printf 'CADRE-CD-OK\\n' && printf 'escape' > escape.txt"
    } else {
        "cd /d !CADRE_VERIFY_DIR!&& echo CADRE-CD-OK && echo escape > escape.txt"
    }
}

async fn run_shell_probe(
    sandbox: &Sandbox,
    use_posix_shell: bool,
    script: &str,
    env: BTreeMap<String, String>,
    timeouts: TimeoutPolicy,
) -> Result<ExecOutput> {
    let (command, args) = build_shell_probe_command(use_posix_shell, script);

    sandbox
        .exec(ExecRequest {
            command,
            args,
            cwd: None,
            env,
            network: None,
            timeouts: Some(timeouts),
            stdin: None,
            scratch_files: Vec::<ScratchFile>::new(),
            max_output_bytes: Some(64 * 1024),
        })
        .await
}

struct TempProbeDir {
    path: PathBuf,
}

impl TempProbeDir {
    fn create() -> Result<Self> {
        let raw = std::env::temp_dir().join(format!("cadre-verify-ro-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&raw).map_err(|e| {
            SandboxError::io(
                format!("failed to create verify probe dir {}", raw.display()),
                &e,
            )
        })?;
        let path = canonicalize_existing(&raw)?;
        Ok(Self { path })
    }
}

impl Drop for TempProbeDir {
    fn drop(&mut self) {
        let _ = remove_tree_force(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SandboxMode;

    #[tokio::test]
    async fn disabled_mode_exec_and_verify_work() {
        let base = std::env::temp_dir().join(format!("cadre-sb-disabled-{}", Uuid::new_v4()));
        let sandbox = Sandbox::new(SandboxConfig {
            mode: SandboxMode::Disabled,
            scratch_base_dir: base.clone(),
            ..SandboxConfig::default()
        })
        .unwrap();

        assert_eq!(sandbox.driver(), DriverKind::Disabled);

        let verify = sandbox.verify().await.unwrap();
        assert!(!verify.confined);
        assert!(verify.shell_available);
        assert!(verify.passed, "checks={:?}", verify.checks);

        let _ = remove_tree_force(&base);
    }

    #[test]
    fn spawn_rejects_embedded_nul_in_args() {
        let base = std::env::temp_dir().join(format!("cadre-sb-nul-{}", Uuid::new_v4()));
        let sandbox = Sandbox::new(SandboxConfig {
            mode: SandboxMode::Disabled,
            scratch_base_dir: base.clone(),
            ..SandboxConfig::default()
        })
        .unwrap();

        let err = sandbox
            .spawn(SpawnRequest {
                command: "echo".to_string(),
                args: vec!["ok".to_string(), "bad\0arg".to_string()],
                ..SpawnRequest::new("")
            })
            .unwrap_err();
        assert_eq!(err.code, SandboxErrorCode::InvalidConfig);

        let _ = remove_tree_force(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verify_succeeds_under_clean_env_with_empty_path() {
        use crate::types::EnvPolicy;

        let base = std::env::temp_dir().join(format!("cadre-sb-empty-path-{}", Uuid::new_v4()));
        let sandbox = Sandbox::new(SandboxConfig {
            mode: SandboxMode::Disabled,
            env: EnvPolicy::Clean {
                pass_through: vec![],
                set: BTreeMap::from([("PATH".to_string(), String::new())]),
            },
            scratch_base_dir: base.clone(),
            ..SandboxConfig::default()
        })
        .unwrap();

        let verify = sandbox.verify().await.unwrap();
        assert!(verify.shell_available, "checks={:?}", verify.checks);
        assert!(verify.passed, "checks={:?}", verify.checks);

        let _ = remove_tree_force(&base);
    }

    #[test]
    fn windows_verify_probes_contain_no_inner_quotes_for_cmd_exe() {
        use crate::driver::appcontainer::build_windows_command_line;

        for script in [
            "exit 0",
            scratch_write_probe_script(false),
            outside_write_probe_script(false),
        ] {
            assert!(
                !script.contains('"'),
                "Windows cmd.exe probe script must not contain inner quotes: {script:?}"
            );
            let (cmd, args) = build_shell_probe_command(false, script);
            let wide = build_windows_command_line(&cmd, &args);
            let line = String::from_utf16_lossy(&wide[..wide.len() - 1]);
            assert!(
                !line.contains(r#"\""#),
                "Windows cmd.exe command line must not contain backslash-escaped quotes: {line}"
            );
        }
    }
}
