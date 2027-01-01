//! Docker container [`SandboxDriver`] behind `#[cfg(feature = "docker")]`.
//!
//! Maps [`ResolvedFsPolicy`], [`NetworkPolicy`], resource limits, `-e KEY` env
//! passthrough (never leaking secret values in argv), unique `--name` +
//! `docker rm -f` teardown on cancel/timeout, and configurable verification
//! probes with container-native auto-fallback (`sh` → `python3` → `node`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::drivers::{
    BoxFuture, PreparedSpawn, ProbeCommandBuilder, ProbeStrategy, SandboxDriver,
    build_container_probe_command,
};
use crate::error::SandboxError;
use crate::policy::{is_strictly_inside, normalize_lexical};
use crate::process::{ConfinedChild, OutputCaptureOptions, ProcessSpawnRequest};
use crate::scratch::{env_key_eq, env_set_with_case};
use crate::types::{SandboxCapabilities, SandboxMechanism, TimeoutPolicy};

/// Container `ulimit` resource restriction (`--ulimit <type>=<soft>:<hard>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerUlimit {
    #[serde(rename = "type")]
    pub kind: String,
    pub soft: u64,
    pub hard: u64,
}

/// Optional container resource caps passed to `docker run`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerResourceLimits {
    #[serde(default, rename = "cpuShares")]
    pub cpu_shares: Option<u64>,
    #[serde(default, rename = "memoryMb")]
    pub memory_mb: Option<u64>,
    #[serde(default, rename = "pidsLimit")]
    pub pids_limit: Option<u64>,
    #[serde(default)]
    pub ulimits: Vec<DockerUlimit>,
}

/// Configurable container probe runtime used during `Sandbox::verify()`.
#[derive(Clone, Default)]
pub enum DockerProbeCommand {
    /// Automatically detect and try `sh` → `python3` → `node` inside the container.
    #[default]
    AutoFallback,
    /// Use a specific container shell/runtime binary (e.g. `"sh"`, `"python3"`, `"node"`).
    Runtime(String),
    /// Use a fully custom probe command builder.
    Custom(ProbeCommandBuilder),
}

impl std::fmt::Debug for DockerProbeCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AutoFallback => f.write_str("DockerProbeCommand::AutoFallback"),
            Self::Runtime(rt) => f
                .debug_tuple("DockerProbeCommand::Runtime")
                .field(rt)
                .finish(),
            Self::Custom(_) => f.write_str("DockerProbeCommand::Custom(..)"),
        }
    }
}

/// Configuration for [`DockerSandboxDriver`].
#[must_use]
#[derive(Debug, Clone)]
pub struct DockerSandboxDriverOptions {
    /// Docker image name (e.g., `"node:26-slim"`).
    pub image: String,
    /// Docker CLI binary (defaults to `"docker"`).
    pub docker_command: String,
    /// Optional container resource limits.
    pub resources: Option<DockerResourceLimits>,
    /// Additional raw arguments inserted into `docker run` before the image name.
    pub extra_run_args: Vec<String>,
    /// Verification probe command strategy for `Sandbox::verify()`.
    pub probe_command: DockerProbeCommand,
}

impl DockerSandboxDriverOptions {
    /// Create driver options targeting `image` with sensible defaults.
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            docker_command: "docker".to_owned(),
            resources: None,
            extra_run_args: Vec::new(),
            probe_command: DockerProbeCommand::AutoFallback,
        }
    }

    /// Override the `docker` CLI binary name or path.
    pub fn docker_command(mut self, command: impl Into<String>) -> Self {
        self.docker_command = command.into();
        self
    }

    /// Attach container resource limits.
    pub fn resources(mut self, resources: DockerResourceLimits) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Append extra `docker run` arguments.
    pub fn extra_run_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extra_run_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Configure how `Sandbox::verify()` executes probes inside the container.
    pub fn probe_command(mut self, probe: DockerProbeCommand) -> Self {
        self.probe_command = probe;
        self
    }
}

/// Docker container confinement driver.
#[derive(Debug, Clone)]
pub struct DockerSandboxDriver {
    image: String,
    docker_command: String,
    resources: Option<DockerResourceLimits>,
    extra_run_args: Vec<String>,
    probe_command: DockerProbeCommand,
}

impl DockerSandboxDriver {
    /// Construct a new [`DockerSandboxDriver`], validating that `image` is non-empty.
    pub fn new(options: DockerSandboxDriverOptions) -> Result<Self, SandboxError> {
        let image = options.image.trim().to_owned();
        if image.is_empty() {
            return Err(SandboxError::PolicyDenied(
                "DockerSandboxDriver requires a non-empty image name".to_owned(),
            ));
        }
        let docker_command = if options.docker_command.trim().is_empty() {
            "docker".to_owned()
        } else {
            options.docker_command.trim().to_owned()
        };
        Ok(Self {
            image,
            docker_command,
            resources: options.resources,
            extra_run_args: options.extra_run_args,
            probe_command: options.probe_command,
        })
    }

    fn append_resource_args(&self, args: &mut Vec<String>) {
        let Some(ref res) = self.resources else {
            return;
        };
        if let Some(cpu) = res.cpu_shares {
            args.push("--cpu-shares".to_owned());
            args.push(cpu.to_string());
        }
        if let Some(mem) = res.memory_mb {
            args.push("--memory".to_owned());
            args.push(format!("{mem}m"));
        }
        if let Some(pids) = res.pids_limit {
            args.push("--pids-limit".to_owned());
            args.push(pids.to_string());
        }
        for u in &res.ulimits {
            args.push("--ulimit".to_owned());
            args.push(format!("{}={}:{}", u.kind, u.soft, u.hard));
        }
    }

    /// Build the `docker run ...` argument vector for `prepared`.
    pub fn build_run_args(
        &self,
        prepared: &PreparedSpawn,
        container_name: Option<&str>,
        nested_read_only: &[PathBuf],
    ) -> Vec<String> {
        let mut args = vec![
            "run".to_owned(),
            "--rm".to_owned(),
            "--init".to_owned(),
            "-i".to_owned(),
        ];
        if let Some(name) = container_name {
            args.push("--name".to_owned());
            args.push(name.to_owned());
        }
        args.push("--network".to_owned());
        args.push(if prepared.request.network.is_online() {
            "bridge".to_owned()
        } else {
            "none".to_owned()
        });

        self.append_resource_args(&mut args);

        let mut rw_mounts = BTreeSet::new();
        let mut read_only_mounts = BTreeSet::new();

        for dir in &prepared.fs.requested_writable {
            let resolved = normalize_lexical(dir);
            if rw_mounts.insert(resolved.clone()) {
                let s = resolved.to_string_lossy();
                args.push("-v".to_owned());
                args.push(format!("{s}:{s}:rw"));
            }
        }
        if let Some(ref scratch) = prepared.scratch_dir {
            let resolved = normalize_lexical(scratch);
            if rw_mounts.insert(resolved.clone()) {
                let s = resolved.to_string_lossy();
                args.push("-v".to_owned());
                args.push(format!("{s}:{s}:rw"));
            }
        }

        for ro in prepared
            .fs
            .read_only_paths
            .iter()
            .chain(nested_read_only.iter())
        {
            let resolved = normalize_lexical(ro);
            if read_only_mounts.insert(resolved.clone()) {
                let s = resolved.to_string_lossy();
                args.push("-v".to_owned());
                args.push(format!("{s}:{s}:ro"));
            }
        }

        let explicit_reads: Vec<PathBuf> = if prepared.fs.explicit_read_roots.is_empty() {
            prepared
                .request
                .readable_roots
                .iter()
                .map(|p| normalize_lexical(p))
                .collect()
        } else {
            prepared
                .fs
                .explicit_read_roots
                .iter()
                .map(|p| normalize_lexical(p))
                .collect()
        };
        for dir in explicit_reads {
            if !rw_mounts.contains(&dir) && read_only_mounts.insert(dir.clone()) {
                let s = dir.to_string_lossy();
                args.push("-v".to_owned());
                args.push(format!("{s}:{s}:ro"));
            }
        }

        args.push("-w".to_owned());
        args.push(prepared.cwd.to_string_lossy().into_owned());

        // Pass `-e KEY` without `=VALUE` so values are inherited from the docker CLI env
        // instead of leaking credentials into host process argv / `ps`.
        for key in prepared.env.keys() {
            if !env_key_eq(key, "PATH", cfg!(windows)) {
                args.push("-e".to_owned());
                args.push(key.clone());
            }
        }

        if !self.extra_run_args.is_empty() {
            args.extend(self.extra_run_args.iter().cloned());
        }

        args.push(self.image.clone());
        args.push(prepared.target_command.clone());
        args.extend(prepared.target_args.iter().cloned());
        args
    }
}

fn merge_docker_child_env(
    mut host_env: BTreeMap<String, String>,
    prepared_env: &BTreeMap<String, String>,
    case_insensitive: bool,
) -> BTreeMap<String, String> {
    for (k, v) in prepared_env {
        if !env_key_eq(k, "PATH", case_insensitive) {
            env_set_with_case(&mut host_env, k.clone(), v.clone(), case_insensitive);
        }
    }
    host_env
}

async fn remove_container_best_effort(
    docker_command: String,
    container_name: String,
    cwd: PathBuf,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let host_env: BTreeMap<String, String> = std::env::vars().collect();
    for _ in 0..20 {
        let Ok(child) = ConfinedChild::spawn(ProcessSpawnRequest {
            command: docker_command.clone(),
            args: vec!["rm".to_owned(), "-f".to_owned(), container_name.clone()],
            cwd: cwd.clone(),
            env: host_env.clone(),
            timeout: Some(TimeoutPolicy::from_millis(Some(5_000), None, None)),
            kill_grace: None,
            #[cfg(unix)]
            inherited_fds: Vec::new(),
            process_group: None,
        }) else {
            return;
        };
        let Ok(res) = child
            .wait_with_output(OutputCaptureOptions::default())
            .await
        else {
            return;
        };
        if res.exit_code == 0 {
            return;
        }
        let stderr = res.stderr.to_ascii_lowercase();
        if stderr.contains("no such container") {
            return;
        }
        if !stderr.contains("already in progress") || Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

impl SandboxDriver for DockerSandboxDriver {
    fn mechanism(&self) -> SandboxMechanism {
        SandboxMechanism::Docker
    }

    fn confined(&self) -> bool {
        true
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            loopback: true,
            forward_host_ports: false,
            loopback_listeners: false,
        }
    }

    fn probe_strategy(&self) -> ProbeStrategy {
        match &self.probe_command {
            DockerProbeCommand::AutoFallback => ProbeStrategy::ContainerAutoFallback,
            DockerProbeCommand::Runtime(rt) => {
                let runtime = rt.clone();
                ProbeStrategy::Custom(Arc::new(move |kind| {
                    build_container_probe_command(&runtime, kind)
                }))
            }
            DockerProbeCommand::Custom(builder) => ProbeStrategy::Custom(Arc::clone(builder)),
        }
    }

    fn check_available(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async move {
            let host_env: BTreeMap<String, String> = std::env::vars().collect();
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let child = ConfinedChild::spawn(ProcessSpawnRequest {
                command: self.docker_command.clone(),
                args: vec![
                    "info".to_owned(),
                    "--format".to_owned(),
                    "{{.ServerVersion}}".to_owned(),
                ],
                cwd,
                env: host_env,
                timeout: Some(TimeoutPolicy::from_millis(Some(10_000), None, None)),
                kill_grace: None,
                #[cfg(unix)]
                inherited_fds: Vec::new(),
                process_group: None,
            })
            .map_err(|err| {
                SandboxError::DriverUnavailable(format!("Docker daemon unavailable: {err}"))
            })?;
            let res = child
                .wait_with_output(OutputCaptureOptions::default())
                .await
                .map_err(|err| {
                    SandboxError::DriverUnavailable(format!("Docker daemon unavailable: {err}"))
                })?;
            if res.exit_code != 0 || res.timed_out {
                let detail = res.stderr.trim();
                let msg = if detail.is_empty() {
                    format!("exit {}", res.exit_code)
                } else {
                    detail.to_owned()
                };
                return Err(SandboxError::DriverUnavailable(format!(
                    "Docker daemon unavailable: {msg}"
                )));
            }
            Ok(())
        })
    }

    fn spawn(&self, prepared: PreparedSpawn) -> BoxFuture<'_, Result<ConfinedChild, SandboxError>> {
        Box::pin(async move {
            if !prepared.listeners.is_empty() {
                return Err(SandboxError::DriverUnavailable(
                    "DockerSandboxDriver does not support loopback listener handoff".to_owned(),
                ));
            }
            if !prepared.forward_host_ports.is_empty() {
                return Err(SandboxError::DriverUnavailable(
                    "DockerSandboxDriver does not support loopback host port forwarding".to_owned(),
                ));
            }

            let mut nested_read_only = Vec::new();
            for denied in &prepared.fs.strict_deny_write_roots {
                let inside = prepared
                    .fs
                    .requested_writable
                    .iter()
                    .any(|w| is_strictly_inside(w, denied));
                if inside && std::fs::symlink_metadata(denied).is_ok() {
                    nested_read_only.push(denied.clone());
                }
            }

            let short_id = &Uuid::new_v4().simple().to_string()[..12];
            let container_name = format!("cadre-sbx-{short_id}");

            let child_env =
                merge_docker_child_env(std::env::vars().collect(), &prepared.env, cfg!(windows));

            let run_args = self.build_run_args(&prepared, Some(&container_name), &nested_read_only);
            let mut child = ConfinedChild::spawn(ProcessSpawnRequest {
                command: self.docker_command.clone(),
                args: run_args,
                cwd: prepared.cwd.clone(),
                env: child_env,
                timeout: prepared.request.timeout,
                kill_grace: prepared.request.kill_grace,
                #[cfg(unix)]
                inherited_fds: Vec::new(),
                process_group: prepared.process_group,
            })?;

            let docker_cmd = self.docker_command.clone();
            let cleanup_cwd = Path::new(&prepared.cwd).to_path_buf();
            child.set_post_kill_hook(Box::new(move || {
                Box::pin(remove_container_best_effort(
                    docker_cmd,
                    container_name,
                    cleanup_cwd,
                ))
            }));

            Ok(child)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ResolvedFsPolicy;
    use crate::types::{NetworkPolicy, SpawnRequest};

    #[test]
    fn rejects_empty_image_name() {
        let err = DockerSandboxDriver::new(DockerSandboxDriverOptions::new("   ")).unwrap_err();
        assert_eq!(err.code(), "SANDBOX_POLICY_DENIED");
    }

    #[cfg(unix)]
    #[test]
    fn golden_docker_run_args_match_v025_byte_for_byte() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("golden")
            .join("sandbox")
            .join("docker-args.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .expect("fixtures/golden/sandbox/docker-args.json should exist");
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let cases = doc["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 3);

        let str_list = |v: &serde_json::Value| -> Vec<String> {
            v.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let path_list = |v: &serde_json::Value| -> Vec<PathBuf> {
            str_list(v).into_iter().map(PathBuf::from).collect()
        };

        for case in cases {
            let id = case["id"].as_str().unwrap();
            let d_opts = &case["driverOptions"];
            let mut opts =
                DockerSandboxDriverOptions::new(d_opts["image"].as_str().unwrap().to_owned());
            if let Some(res_val) = d_opts.get("resources")
                && !res_val.is_null()
            {
                let limits: DockerResourceLimits = serde_json::from_value(res_val.clone()).unwrap();
                opts = opts.resources(limits);
            }
            if let Some(extra) = d_opts.get("extraRunArgs") {
                opts = opts.extra_run_args(str_list(extra));
            }
            let driver = DockerSandboxDriver::new(opts).unwrap();

            let prep = &case["prepared"];
            let mode = prep["request"]["network"]["mode"].as_str().unwrap();
            let network = match mode {
                "online" => NetworkPolicy::online(),
                "loopback" => NetworkPolicy::loopback(),
                _ => NetworkPolicy::none(),
            };
            let env: BTreeMap<String, String> = prep["env"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect();
            let cwd = PathBuf::from(prep["cwd"].as_str().unwrap());
            let prepared = PreparedSpawn {
                request: SpawnRequest::new(prep["targetCommand"].as_str().unwrap(), &cwd)
                    .network(network),
                cwd,
                target_command: prep["targetCommand"].as_str().unwrap().to_owned(),
                target_args: str_list(&prep["targetArgs"]),
                fs: ResolvedFsPolicy {
                    read_roots: path_list(&prep["readRoots"]),
                    explicit_read_roots: path_list(&prep["explicitReadRoots"]),
                    writable_dirs: path_list(&prep["writableDirs"]),
                    requested_writable: path_list(&prep["requestedWritable"]),
                    read_only_paths: path_list(&prep["readOnlyPaths"]),
                    strict_deny_write_roots: path_list(&prep["strictDenyWriteRoots"]),
                    default_deny_parent_roots: path_list(&prep["defaultDenyParentRoots"]),
                },
                env,
                extra_path: Vec::new(),
                invocation_dir: prep["invocationDir"].as_str().map(PathBuf::from),
                scratch_dir: prep["scratchDir"].as_str().map(PathBuf::from),
                home_dir: None,
                allowed_loopback_ports: Vec::new(),
                allow_local_loopback: false,
                forward_host_ports: Vec::new(),
                unix_socket_dir: None,
                listeners: Vec::new(),
                helper_path: None,
                process_group: None,
            };

            let b_opts = &case["buildOptions"];
            let container_name = b_opts["containerName"].as_str();
            let nested_ro = path_list(&b_opts["nestedReadOnly"]);
            let actual = driver.build_run_args(&prepared, container_name, &nested_ro);
            let expected = str_list(&case["expectedArgs"]);
            assert_eq!(actual, expected, "Docker golden mismatch for case `{id}`");
            // Security invariant: secret values must NEVER appear in argv.
            assert!(
                !actual.iter().any(|a| a.contains("do-not-leak")),
                "Docker argv leaked secret value in case `{id}`"
            );
        }
    }

    #[test]
    fn docker_run_args_apply_limits_network_and_never_leak_secret_values() {
        let driver = DockerSandboxDriver::new(
            DockerSandboxDriverOptions::new("node:26-slim")
                .resources(DockerResourceLimits {
                    cpu_shares: Some(512),
                    memory_mb: Some(1024),
                    pids_limit: Some(128),
                    ulimits: vec![DockerUlimit {
                        kind: "nofile".to_owned(),
                        soft: 1024,
                        hard: 2048,
                    }],
                })
                .extra_run_args(["--cap-drop=ALL"]),
        )
        .unwrap();

        let cwd = std::env::temp_dir();
        let env = BTreeMap::from([
            ("API_TOKEN".to_owned(), "super-secret-value".to_owned()),
            ("PATH".to_owned(), "/usr/bin".to_owned()),
        ]);
        let prepared = PreparedSpawn {
            request: SpawnRequest::new("node", &cwd).network(NetworkPolicy::none()),
            cwd: cwd.clone(),
            target_command: "node".to_owned(),
            target_args: vec!["-e".to_owned(), "console.log(1)".to_owned()],
            fs: ResolvedFsPolicy {
                read_roots: Vec::new(),
                explicit_read_roots: Vec::new(),
                writable_dirs: vec![cwd.clone()],
                requested_writable: vec![cwd],
                read_only_paths: Vec::new(),
                strict_deny_write_roots: Vec::new(),
                default_deny_parent_roots: Vec::new(),
            },
            env,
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
        };

        let args = driver.build_run_args(&prepared, Some("cadre-test-ctr"), &[]);
        assert!(args.windows(2).any(|w| w == ["--name", "cadre-test-ctr"]));
        assert!(args.windows(2).any(|w| w == ["--network", "none"]));
        assert!(args.windows(2).any(|w| w == ["--memory", "1024m"]));
        assert!(args.windows(2).any(|w| w == ["--pids-limit", "128"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--ulimit", "nofile=1024:2048"])
        );
        assert!(args.contains(&"--cap-drop=ALL".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-e", "API_TOKEN"]));
        assert!(!args.windows(2).any(|w| w == ["-e", "PATH"]));
        assert!(!args.iter().any(|a| a.contains("super-secret-value")));
    }

    #[test]
    fn docker_child_env_merge_skips_path_and_dedups_case_insensitively() {
        let host_env = BTreeMap::from([
            ("Path".to_owned(), "C:\\Windows\\System32".to_owned()),
            ("Temp".to_owned(), "C:\\HostTemp".to_owned()),
        ]);
        let prepared_env = BTreeMap::from([
            ("Path".to_owned(), "/container/bin".to_owned()),
            ("PATH".to_owned(), "/other/bin".to_owned()),
            ("TEMP".to_owned(), "C:\\SandboxTemp".to_owned()),
            ("API_TOKEN".to_owned(), "secret".to_owned()),
        ]);

        let merged = merge_docker_child_env(host_env, &prepared_env, true);
        assert_eq!(
            merged.get("Path").map(String::as_str),
            Some("C:\\Windows\\System32")
        );
        assert!(!merged.contains_key("PATH"));
        let temp_keys: Vec<&String> = merged
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("TEMP"))
            .collect();
        assert_eq!(temp_keys, vec!["TEMP"]);
        assert_eq!(
            merged.get("TEMP").map(String::as_str),
            Some("C:\\SandboxTemp")
        );
        assert_eq!(merged.get("API_TOKEN").map(String::as_str), Some("secret"));
    }
}
