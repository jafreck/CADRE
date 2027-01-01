use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use crate::driver::{DriverInvocation, PolicyMountMode, resolve_policy_mounts};
use crate::error::{Result, SandboxError};
use crate::process::{ConfinedChild, TeardownHook, TeardownReason};
use crate::scratch::InvocationScratch;
use crate::types::{DockerConfig, NetworkMode};

const DOCKER_RM_TIMEOUT: Duration = Duration::from_secs(5);

/// Fully constructed `docker run` launch plan.
#[derive(Debug, Clone)]
pub struct DockerLaunchPlan {
    pub container_name: String,
    pub docker_bin: PathBuf,
    pub args: Vec<OsString>,
    /// Environment variables forwarded to the container via `-e KEY` (values live
    /// only in the `docker` child process environment, never in `argv`).
    pub forwarded_env: BTreeMap<String, String>,
}

/// Builds the `docker run` argument list and environment forwarding plan.
///
/// Guarantees:
/// - Unique container name (`cadre-sb-<uuid>`) for deterministic teardown.
/// - `--network bridge` for `NetworkMode::Online`, `--network none` for `NetworkMode::None`.
/// - Layered bind mounts: `read_roots` (ro), `write_roots` (rw), `scratch` (rw),
///   and `deny_write_roots` (ro bind).
/// - Secret-safe `-e KEY` env forwarding with zero secret values placed on `argv`.
pub fn build_docker_plan(
    docker: &DockerConfig,
    invocation: &DriverInvocation,
    scratch_root: &Path,
    path_exists: impl Fn(&Path) -> bool,
) -> Result<DockerLaunchPlan> {
    if docker.image.trim().is_empty() {
        return Err(SandboxError::invalid_config(
            "docker.image must not be empty",
        ));
    }

    let docker_bin = docker
        .docker_bin
        .clone()
        .unwrap_or_else(|| PathBuf::from("docker"));
    let container_name = format!("cadre-sb-{}", Uuid::new_v4().simple());

    let mut args: Vec<OsString> = Vec::with_capacity(48);
    args.push("run".into());
    args.push("--rm".into());
    args.push("--init".into());
    args.push("--name".into());
    args.push(container_name.clone().into());

    if docker.pull {
        args.push("--pull".into());
        args.push("always".into());
    }

    if invocation.pipe_stdin {
        args.push("-i".into());
    }

    args.push("--network".into());
    match invocation.network {
        NetworkMode::Online => args.push("bridge".into()),
        NetworkMode::None => args.push("none".into()),
    }

    if let Some(user) = &docker.user {
        args.push("--user".into());
        args.push(user.into());
    }

    // Resolve bind mounts with full hierarchy precedence:
    // deny_write_roots > scratch_root / write_roots > read_roots, emitted shallowest-first.
    let resolved_mounts = resolve_policy_mounts(&invocation.fs_policy, scratch_root, &path_exists);
    for deny in &resolved_mounts.skipped_nonexistent_denies {
        warn!(
            path = %deny.display(),
            "skipping non-existent deny_write_root in docker to avoid mutating host filesystem"
        );
    }
    for (path, mode) in resolved_mounts.mounts {
        push_bind_mount(&mut args, &path, mode == PolicyMountMode::ReadOnly)?;
    }

    // Working directory inside container.
    args.push("-w".into());
    args.push(invocation.cwd.as_os_str().to_os_string());

    // Forward environment keys only (`-e KEY`), keeping values out of `argv`.
    for key in invocation.env.keys() {
        args.push("-e".into());
        args.push(key.into());
    }

    for extra in &docker.extra_args {
        args.push(extra.into());
    }

    args.push(docker.image.clone().into());
    args.push(invocation.command.clone().into());
    for arg in &invocation.args {
        args.push(arg.into());
    }

    Ok(DockerLaunchPlan {
        container_name,
        docker_bin,
        args,
        forwarded_env: invocation.env.clone(),
    })
}

fn validate_mount_path(path: &Path) -> Result<String> {
    let text = path.to_string_lossy().into_owned();
    if text.contains(',') || text.contains('\n') || text.contains('\r') || text.contains('\0') {
        return Err(SandboxError::invalid_path(format!(
            "Docker --mount path contains forbidden character (',' or control char): {text:?}"
        )));
    }
    Ok(text)
}

fn push_bind_mount(args: &mut Vec<OsString>, path: &Path, readonly: bool) -> Result<()> {
    let clean = validate_mount_path(path)?;
    let spec = if readonly {
        format!("type=bind,src={clean},dst={clean},readonly")
    } else {
        format!("type=bind,src={clean},dst={clean}")
    };
    args.push("--mount".into());
    args.push(spec.into());
    Ok(())
}

#[derive(Debug)]
struct DockerTeardownHook {
    docker_bin: PathBuf,
    container_name: String,
}

impl TeardownHook for DockerTeardownHook {
    fn teardown(&self, reason: TeardownReason) {
        if reason == TeardownReason::CleanExit {
            // `docker run --rm` already removes containers on clean exit; skip spawning `docker rm`.
            return;
        }

        let mut child = match std::process::Command::new(&self.docker_bin)
            .args(["rm", "-f", &self.container_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                warn!(
                    container = %self.container_name,
                    error = %err,
                    "failed to spawn `docker rm -f` during container teardown"
                );
                return;
            }
        };

        let deadline = Instant::now() + DOCKER_RM_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        warn!(
                            container = %self.container_name,
                            timeout_secs = DOCKER_RM_TIMEOUT.as_secs(),
                            "`docker rm -f` timed out during container teardown; killing CLI"
                        );
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    warn!(
                        container = %self.container_name,
                        error = %err,
                        "failed while waiting on `docker rm -f` during container teardown"
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
            }
        }
    }
}

pub(crate) fn spawn_docker(
    docker: &DockerConfig,
    invocation: &DriverInvocation,
    scratch: InvocationScratch,
    cancel: CancellationToken,
) -> Result<ConfinedChild> {
    let plan = build_docker_plan(docker, invocation, scratch.root(), Path::exists)?;

    let mut cmd = Command::new(&plan.docker_bin);
    cmd.args(&plan.args);

    // Preserve host `DOCKER_CONFIG` (for Docker Desktop/OrbStack/Colima contexts) before
    // overlaying `HOME` from `forwarded_env`; `DOCKER_CONFIG` is not passed via `-e`,
    // so it stays private to the host `docker` CLI process.
    if std::env::var_os("DOCKER_CONFIG").is_none()
        && !plan.forwarded_env.contains_key("DOCKER_CONFIG")
        && let Some(host_home) = std::env::var_os("HOME")
    {
        let docker_cfg_dir = PathBuf::from(host_home).join(".docker");
        if docker_cfg_dir.is_dir() {
            cmd.env("DOCKER_CONFIG", docker_cfg_dir);
        }
    }

    // Supply forwarded values via child environment (matches `-e KEY` without argv leak).
    cmd.envs(&plan.forwarded_env);

    let teardown = DockerTeardownHook {
        docker_bin: plan.docker_bin,
        container_name: plan.container_name,
    };

    ConfinedChild::spawn_tokio_command(
        &mut cmd,
        invocation.pipe_stdin,
        scratch,
        Some(Box::new(teardown)),
        cancel,
        invocation.timeout_policy,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::policy::ResolvedFsPolicy;
    use crate::types::{FsPolicy, TimeoutPolicy};

    fn extract_mount_destinations(args: &[String]) -> Vec<String> {
        args.windows(2)
            .filter(|w| w[0] == "--mount")
            .filter_map(|w| {
                w[1].split(',')
                    .find_map(|part| part.strip_prefix("dst="))
                    .map(ToOwned::to_owned)
            })
            .collect()
    }

    #[test]
    fn docker_plan_forwards_env_without_argv_secret_leaks_and_deduplicates_mounts() {
        let docker = DockerConfig {
            image: "alpine:3.20".to_string(),
            docker_bin: None,
            user: Some("1000:1000".to_string()),
            extra_args: vec!["--read-only".to_string()],
            pull: false,
        };
        // Resolve via `ResolvedFsPolicy::resolve()` so `write_roots` also appear in `read_roots`.
        let fs_policy = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![PathBuf::from("/ro")],
                write_roots: vec![PathBuf::from("/work")],
                deny_write_roots: vec![PathBuf::from("/work/.git"), PathBuf::from("/work/missing")],
            },
            &[],
        )
        .unwrap();
        let inv = DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "env".to_string()],
            cwd: PathBuf::from("/work"),
            env: BTreeMap::from([
                (
                    "API_SECRET".to_string(),
                    "super-secret-token-value".to_string(),
                ),
                ("HOME".to_string(), "/tmp/cadre/inv-1/home".to_string()),
            ]),
            fs_policy,
            network: NetworkMode::None,
            pipe_stdin: true,
            timeout_policy: TimeoutPolicy::default(),
        };

        let plan = build_docker_plan(&docker, &inv, Path::new("/tmp/cadre/inv-1"), |p| {
            p != Path::new("/work/missing")
        })
        .unwrap();

        let strs: Vec<String> = plan
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(plan.container_name.starts_with("cadre-sb-"));
        assert!(strs.windows(2).any(|w| w == ["--network", "none"]));
        assert!(strs.windows(2).any(|w| w == ["--user", "1000:1000"]));
        assert!(strs.contains(&"-i".to_string()));
        assert!(strs.contains(&"--read-only".to_string()));

        // Secret value MUST NOT appear anywhere in argv!
        assert!(
            !strs.iter().any(|s| s.contains("super-secret-token-value")),
            "secret leaked into docker argv: {strs:?}"
        );
        // Key MUST be passed via `-e KEY`.
        assert!(strs.windows(2).any(|w| w == ["-e", "API_SECRET"]));
        assert_eq!(
            plan.forwarded_env.get("API_SECRET").unwrap(),
            "super-secret-token-value"
        );

        // Zero duplicate mount destinations (would fail Docker with `Duplicate mount point`).
        let dsts = extract_mount_destinations(&strs);
        let unique: BTreeSet<&String> = dsts.iter().collect();
        assert_eq!(
            dsts.len(),
            unique.len(),
            "duplicate Docker mount points detected: {dsts:?}"
        );

        // `/work` must be mounted read-write only once (no duplicate readonly mount).
        assert!(!strs.contains(&"type=bind,src=/work,dst=/work,readonly".to_string()));
        let rw_pos = strs
            .iter()
            .position(|s| s == "type=bind,src=/work,dst=/work")
            .unwrap();
        let deny_pos = strs
            .iter()
            .position(|s| s == "type=bind,src=/work/.git,dst=/work/.git,readonly")
            .unwrap();
        assert!(deny_pos > rw_pos);
        assert!(!strs.iter().any(|s| s.contains("/work/missing")));
    }

    #[test]
    fn docker_mount_precedence_resolves_exact_collisions() {
        let docker = DockerConfig {
            image: "alpine:3.20".to_string(),
            docker_bin: None,
            user: None,
            extra_args: vec![],
            pull: false,
        };
        let fs_policy = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![PathBuf::from("/shared"), PathBuf::from("/scratch-same")],
                write_roots: vec![PathBuf::from("/shared")],
                deny_write_roots: vec![PathBuf::from("/shared")],
            },
            &[],
        )
        .unwrap();
        let inv = DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec![],
            cwd: PathBuf::from("/scratch-same"),
            env: BTreeMap::new(),
            fs_policy,
            network: NetworkMode::None,
            pipe_stdin: false,
            timeout_policy: TimeoutPolicy::default(),
        };

        let plan = build_docker_plan(&docker, &inv, Path::new("/scratch-same"), |_| true).unwrap();
        let strs: Vec<String> = plan
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        let dsts = extract_mount_destinations(&strs);
        let unique: BTreeSet<&String> = dsts.iter().collect();
        assert_eq!(dsts.len(), unique.len(), "duplicate dsts: {dsts:?}");

        // deny_write_roots beats write_roots & read_roots for `/shared`.
        assert!(strs.contains(&"type=bind,src=/shared,dst=/shared,readonly".to_string()));
        assert!(!strs.contains(&"type=bind,src=/shared,dst=/shared".to_string()));

        // scratch_root beats read_roots for `/scratch-same`.
        assert!(strs.contains(&"type=bind,src=/scratch-same,dst=/scratch-same".to_string()));
        assert!(
            !strs.contains(&"type=bind,src=/scratch-same,dst=/scratch-same,readonly".to_string())
        );
    }

    #[test]
    fn docker_nested_write_under_deny_and_read_under_write_respect_precedence() {
        let docker = DockerConfig {
            image: "alpine:3.20".to_string(),
            docker_bin: None,
            user: None,
            extra_args: vec![],
            pull: false,
        };
        let fs_policy = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![PathBuf::from("/workspace/fixtures")],
                write_roots: vec![
                    PathBuf::from("/workspace"),
                    PathBuf::from("/workspace/.git/hooks"),
                    PathBuf::from("/standalone-denied/sub"),
                ],
                deny_write_roots: vec![
                    PathBuf::from("/workspace/.git"),
                    PathBuf::from("/standalone-denied"),
                ],
            },
            &[PathBuf::from("/scratch/inv-1/extra-ro")],
        )
        .unwrap();
        let inv = DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec![],
            cwd: PathBuf::from("/workspace"),
            env: BTreeMap::new(),
            fs_policy,
            network: NetworkMode::None,
            pipe_stdin: false,
            timeout_policy: TimeoutPolicy::default(),
        };

        let plan = build_docker_plan(&docker, &inv, Path::new("/scratch/inv-1"), |_| true).unwrap();
        let strs: Vec<String> = plan
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        // Zero duplicate destinations.
        let dsts = extract_mount_destinations(&strs);
        let unique: BTreeSet<&String> = dsts.iter().collect();
        assert_eq!(dsts.len(), unique.len(), "duplicate dsts: {dsts:?}");

        // Nested write_root inside deny_write_root MUST NEVER be mounted read-write.
        assert!(
            !strs.contains(
                &"type=bind,src=/workspace/.git/hooks,dst=/workspace/.git/hooks".to_string()
            ),
            "nested write_root inside deny_write_root bypassed denial: {strs:?}"
        );
        assert!(
            !strs.contains(
                &"type=bind,src=/standalone-denied/sub,dst=/standalone-denied/sub".to_string()
            ),
            "standalone write_root inside deny_write_root bypassed denial: {strs:?}"
        );
        assert!(
            strs.contains(
                &"type=bind,src=/standalone-denied/sub,dst=/standalone-denied/sub,readonly"
                    .to_string()
            ),
            "standalone write_root inside deny_write_root should be mounted readonly: {strs:?}"
        );
        assert!(
            strs.contains(
                &"type=bind,src=/workspace/.git,dst=/workspace/.git,readonly".to_string()
            )
        );

        // Nested read_root inside write_root or scratch_root MUST NOT be overlaid readonly.
        assert!(
            !strs.iter().any(|s| s.contains("/workspace/fixtures")),
            "nested read_root clobbered writable subtree: {strs:?}"
        );
        assert!(
            strs.contains(&"type=bind,src=/scratch/inv-1,dst=/scratch/inv-1".to_string()),
            "scratch_root must be mounted read-write: {strs:?}"
        );
        assert!(
            !strs.iter().any(|s| s.contains("extra-ro")),
            "nested read_root inside scratch_root clobbered scratch subtree: {strs:?}"
        );
    }

    #[test]
    fn docker_online_uses_bridge_network() {
        let docker = DockerConfig {
            image: "alpine:3.20".to_string(),
            docker_bin: None,
            user: None,
            extra_args: vec![],
            pull: true,
        };
        let inv = DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec![],
            cwd: PathBuf::from("/tmp/cadre/inv-1"),
            env: BTreeMap::new(),
            fs_policy: ResolvedFsPolicy {
                read_roots: vec![],
                write_roots: vec![],
                deny_write_roots: vec![],
            },
            network: NetworkMode::Online,
            pipe_stdin: false,
            timeout_policy: TimeoutPolicy::default(),
        };

        let plan =
            build_docker_plan(&docker, &inv, Path::new("/tmp/cadre/inv-1"), |_| true).unwrap();
        let strs: Vec<String> = plan
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(strs.windows(2).any(|w| w == ["--network", "bridge"]));
        assert!(strs.windows(2).any(|w| w == ["--pull", "always"]));
        assert!(!strs.contains(&"-i".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn docker_teardown_skips_clean_exit_and_invokes_on_forced() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("cadre-docker-td-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("called.txt");
        let fake_docker = dir.join("fake-docker.sh");
        std::fs::write(
            &fake_docker,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_docker, std::fs::Permissions::from_mode(0o700)).unwrap();

        let hook = DockerTeardownHook {
            docker_bin: fake_docker,
            container_name: "cadre-sb-test".to_string(),
        };

        hook.teardown(TeardownReason::CleanExit);
        assert!(!marker.exists(), "CleanExit must not spawn `docker rm -f`");

        hook.teardown(TeardownReason::Forced);
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "rm -f cadre-sb-test"
        );

        let _ = crate::path::remove_tree_force(&dir);
    }
}
