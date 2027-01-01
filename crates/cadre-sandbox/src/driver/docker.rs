use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use crate::driver::DriverInvocation;
use crate::error::{Result, SandboxError};
use crate::process::{ConfinedChild, TeardownHook};
use crate::scratch::InvocationScratch;
use crate::types::{DockerConfig, NetworkMode};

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
///   and `deny_write_roots` (ro bind or read-only tmpfs overlay).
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

    // Bind mount layering: read_roots -> write_roots -> scratch -> deny_write_roots.
    for root in &invocation.fs_policy.read_roots {
        if path_exists(root) {
            push_bind_mount(&mut args, root, true)?;
        }
    }
    for root in &invocation.fs_policy.write_roots {
        if path_exists(root) {
            push_bind_mount(&mut args, root, false)?;
        }
    }
    push_bind_mount(&mut args, scratch_root, false)?;

    for deny in &invocation.fs_policy.deny_write_roots {
        if path_exists(deny) {
            push_bind_mount(&mut args, deny, true)?;
        } else {
            let dst = validate_mount_path(deny)?;
            args.push("--mount".into());
            args.push(format!("type=tmpfs,dst={dst},readonly").into());
        }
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
    fn teardown(&self) {
        let status = std::process::Command::new(&self.docker_bin)
            .args(["rm", "-f", &self.container_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Err(err) = status {
            warn!(
                container = %self.container_name,
                error = %err,
                "failed to invoke `docker rm -f` during container teardown"
            );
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
    use super::*;
    use crate::policy::ResolvedFsPolicy;
    use crate::types::TimeoutPolicy;

    #[test]
    fn docker_plan_forwards_env_without_argv_secret_leaks_and_layers_mounts() {
        let docker = DockerConfig {
            image: "alpine:3.20".to_string(),
            docker_bin: None,
            user: Some("1000:1000".to_string()),
            extra_args: vec!["--read-only".to_string()],
            pull: false,
        };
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
            fs_policy: ResolvedFsPolicy {
                read_roots: vec![PathBuf::from("/ro")],
                write_roots: vec![PathBuf::from("/work")],
                deny_write_roots: vec![PathBuf::from("/work/.git"), PathBuf::from("/work/missing")],
            },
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

        // Existing deny_write_root is mounted readonly after write_root.
        let rw_pos = strs
            .iter()
            .position(|s| s == "type=bind,src=/work,dst=/work")
            .unwrap();
        let deny_pos = strs
            .iter()
            .position(|s| s == "type=bind,src=/work/.git,dst=/work/.git,readonly")
            .unwrap();
        assert!(deny_pos > rw_pos);
        assert!(strs.contains(&"type=tmpfs,dst=/work/missing,readonly".to_string()));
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
}
