use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Default maximum bytes captured per stream (`stdout` and `stderr` individually) by `exec`.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024; // 8 MiB

/// Default grace period between `SIGTERM` and `SIGKILL` during tree termination.
pub const DEFAULT_KILL_GRACE_MS: u64 = 5_000;

/// Default bounded drain window after a child exits, preventing detached grandchildren
/// holding inherited stdio pipes from hanging output collection.
pub const DEFAULT_POST_EXIT_DRAIN_MS: u64 = 250;

fn default_scratch_base_dir() -> PathBuf {
    std::env::temp_dir().join("cadre-sandbox")
}

const fn default_max_output_bytes() -> usize {
    DEFAULT_MAX_OUTPUT_BYTES
}

const fn default_kill_grace_ms() -> u64 {
    DEFAULT_KILL_GRACE_MS
}

const fn default_post_exit_drain_ms() -> u64 {
    DEFAULT_POST_EXIT_DRAIN_MS
}

const fn default_true() -> bool {
    true
}

/// Top-level immutable configuration for a `Sandbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SandboxConfig {
    /// Confinement driver mode (`"auto"`, `"disabled"`, or `{"docker": ...}`).
    #[serde(default)]
    pub mode: SandboxMode,
    /// Filesystem read, write, and deny-write root rules.
    #[serde(default)]
    pub fs_policy: FsPolicy,
    /// Process environment construction policy.
    #[serde(default)]
    pub env: EnvPolicy,
    /// Base directory under which per-invocation scratch directories are created.
    #[serde(default = "default_scratch_base_dir")]
    pub scratch_base_dir: PathBuf,
    /// Additional read-only roots appended to `fs_policy.read_roots`.
    #[serde(default)]
    pub extra_read_roots: Vec<PathBuf>,
    /// Additional entries prepended to `PATH`.
    #[serde(default)]
    pub extra_path: Vec<PathBuf>,
    /// Default network mode (`"online"` or `"none"`), overridable per request.
    #[serde(default)]
    pub network: NetworkMode,
    /// Default three-axis timeout policy, overridable per request.
    #[serde(default)]
    pub timeouts: TimeoutPolicy,
    /// Default maximum bytes captured per stream (`stdout`/`stderr`) in `exec`.
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: usize,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            mode: SandboxMode::default(),
            fs_policy: FsPolicy::default(),
            env: EnvPolicy::default(),
            scratch_base_dir: default_scratch_base_dir(),
            extra_read_roots: Vec::new(),
            extra_path: Vec::new(),
            network: NetworkMode::default(),
            timeouts: TimeoutPolicy::default(),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

/// Confinement driver selection mode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SandboxMode {
    /// Automatically select the native OS confinement driver (`bwrap` on Linux,
    /// `seatbelt` on macOS, `appContainer` on Windows).
    #[default]
    Auto,
    /// Disable OS confinement while retaining scratch isolation, env policy,
    /// process-tree termination, and timeouts.
    Disabled,
    /// Confine execution inside a Docker container.
    Docker(DockerConfig),
}

/// Configuration for the Docker confinement driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DockerConfig {
    /// Container image name or digest (e.g., `"alpine:3.20"`).
    pub image: String,
    /// Optional explicit path to the `docker` CLI binary (defaults to searching `PATH`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker_bin: Option<PathBuf>,
    /// Optional `--user` specification passed to `docker run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Additional raw arguments forwarded to `docker run` before the image name.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Pull the image before running (`--pull always` when `true`).
    #[serde(default)]
    pub pull: bool,
}

/// Filesystem access rules enforced by the confinement driver.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FsPolicy {
    /// Roots readable (read-only) by the confined process.
    #[serde(default)]
    pub read_roots: Vec<PathBuf>,
    /// Roots readable and writable by the confined process.
    #[serde(default)]
    pub write_roots: Vec<PathBuf>,
    /// Roots explicitly denied write access, overriding any enclosing `write_roots`.
    #[serde(default)]
    pub deny_write_roots: Vec<PathBuf>,
}

/// Network access policy for confined processes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum NetworkMode {
    /// Full network access (default).
    #[default]
    Online,
    /// No network access (`--unshare-net`, `(deny network*)`, empty `AppContainer` capabilities,
    /// or `--network none`).
    None,
}

/// Environment variable inheritance policy.
///
/// Never strips or allowlists hardcoded host variables; callers control everything
/// explicitly via `remove`, `pass_through`, and `set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EnvPolicy {
    /// Inherit the host process environment, removing listed keys and applying `set`.
    Inherit {
        #[serde(default)]
        remove: Vec<String>,
        #[serde(default)]
        set: BTreeMap<String, String>,
    },
    /// Start from an empty environment, forwarding only `pass_through` keys and applying `set`.
    Clean {
        #[serde(default)]
        pass_through: Vec<String>,
        #[serde(default)]
        set: BTreeMap<String, String>,
    },
}

impl Default for EnvPolicy {
    fn default() -> Self {
        Self::Inherit {
            remove: Vec::new(),
            set: BTreeMap::new(),
        }
    }
}

/// Three-axis timeout policy plus termination and post-exit pipe-drain bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TimeoutPolicy {
    /// Maximum total wall-clock duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_ms: Option<u64>,
    /// Maximum duration without `stdout`/`stderr` activity in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactivity_ms: Option<u64>,
    /// Maximum duration without an explicit `note_progress()` signal in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_ms: Option<u64>,
    /// Grace window between `SIGTERM` and `SIGKILL` during cancellation or timeout.
    #[serde(default = "default_kill_grace_ms")]
    pub kill_grace_ms: u64,
    /// Maximum time to drain open stdout/stderr pipes after the direct child exits.
    #[serde(default = "default_post_exit_drain_ms")]
    pub post_exit_drain_ms: u64,
}

impl Default for TimeoutPolicy {
    fn default() -> Self {
        Self {
            total_ms: None,
            inactivity_ms: None,
            progress_ms: None,
            kill_grace_ms: DEFAULT_KILL_GRACE_MS,
            post_exit_drain_ms: DEFAULT_POST_EXIT_DRAIN_MS,
        }
    }
}

/// Which timeout axis fired to terminate a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TimeoutAxis {
    Total,
    Inactivity,
    Progress,
}

/// File seeded inside the per-invocation scratch directory prior to launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScratchFile {
    /// Relative path inside the invocation scratch root (no leading `/`, no `..`).
    pub relative_path: PathBuf,
    /// UTF-8 file contents written with mode `0o600` (or `0o700` when `executable` is `true`).
    pub content: String,
    /// Whether to mark the seeded file owner-executable (`0o700` on Unix).
    #[serde(default)]
    pub executable: bool,
}

/// Request parameters for buffered command execution (`Sandbox::exec`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExecRequest {
    /// Executable name (resolved via `PATH`) or path.
    pub command: String,
    /// Arguments passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory for the process (defaults to first `write_root` or scratch `home`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Per-request environment variable overrides.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional network mode override for this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkMode>,
    /// Optional timeout policy override for this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<TimeoutPolicy>,
    /// Optional UTF-8 input written to `stdin` before closing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    /// Files to seed inside the per-invocation scratch directory.
    #[serde(default)]
    pub scratch_files: Vec<ScratchFile>,
    /// Optional per-request cap on captured bytes per stream (`stdout`/`stderr`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
}

impl ExecRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            network: None,
            timeouts: None,
            stdin: None,
            scratch_files: Vec::new(),
            max_output_bytes: None,
        }
    }
}

/// Request parameters for streaming child execution (`Sandbox::spawn`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpawnRequest {
    /// Executable name (resolved via `PATH`) or path.
    pub command: String,
    /// Arguments passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory for the process (defaults to first `write_root` or scratch `home`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Per-request environment variable overrides.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional network mode override for this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkMode>,
    /// Optional timeout policy override for this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<TimeoutPolicy>,
    /// Files to seed inside the per-invocation scratch directory.
    #[serde(default)]
    pub scratch_files: Vec<ScratchFile>,
    /// Whether to attach a piped `stdin` handle (default `true`).
    #[serde(default = "default_true")]
    pub pipe_stdin: bool,
}

impl SpawnRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            network: None,
            timeouts: None,
            scratch_files: Vec::new(),
            pipe_stdin: true,
        }
    }
}

/// Buffered result returned by `Sandbox::exec` or `ConfinedChild::wait_with_output`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExecOutput {
    /// Process exit code, if terminated normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Terminating Unix signal number, if killed by signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Captured `stdout` (lossy UTF-8, bounded by `max_output_bytes`).
    pub stdout: String,
    /// Captured `stderr` (lossy UTF-8, bounded by `max_output_bytes`).
    pub stderr: String,
    /// `true` if `stdout` exceeded `max_output_bytes` and was truncated.
    pub stdout_truncated: bool,
    /// `true` if `stderr` exceeded `max_output_bytes` and was truncated.
    pub stderr_truncated: bool,
    /// Set if the process was terminated because a timeout axis fired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<TimeoutAxis>,
    /// `true` if the process was terminated due to external cancellation.
    pub cancelled: bool,
    /// Elapsed wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

/// Identifier for the active confinement driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DriverKind {
    Bwrap,
    Seatbelt,
    AppContainer,
    Docker,
    Disabled,
}

/// Outcome of an individual probe executed by `Sandbox::verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerifyCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

/// Summary returned by `Sandbox::verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VerifyResult {
    pub driver: DriverKind,
    pub confined: bool,
    pub passed: bool,
    pub shell_available: bool,
    pub checks: Vec<VerifyCheck>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemars::schema_for;

    #[test]
    fn wire_json_matches_camel_case_contract() {
        let cfg = SandboxConfig::default();
        let val = serde_json::to_value(&cfg).unwrap();
        assert_eq!(val["mode"], "auto");
        assert_eq!(val["network"], "online");
        assert_eq!(val["env"]["mode"], "inherit");
        assert!(val["fsPolicy"].is_object());
        assert!(val["scratchBaseDir"].is_string());

        let clean = EnvPolicy::Clean {
            pass_through: vec!["PATH".to_string()],
            set: BTreeMap::from([("FOO".to_string(), "bar".to_string())]),
        };
        let clean_val = serde_json::to_value(&clean).unwrap();
        assert_eq!(clean_val["mode"], "clean");
        assert_eq!(clean_val["passThrough"], serde_json::json!(["PATH"]));
        assert_eq!(clean_val["set"]["FOO"], "bar");

        let docker = SandboxMode::Docker(DockerConfig {
            image: "alpine:3.20".to_string(),
            docker_bin: None,
            user: None,
            extra_args: Vec::new(),
            pull: false,
        });
        let docker_val = serde_json::to_value(&docker).unwrap();
        assert_eq!(docker_val["docker"]["image"], "alpine:3.20");
    }

    #[test]
    fn json_schemas_generate_cleanly() {
        let s1 = serde_json::to_value(schema_for!(SandboxConfig)).unwrap();
        assert!(s1["properties"]["scratchBaseDir"].is_object());
        assert!(s1["properties"]["fsPolicy"].is_object());

        let s2 = serde_json::to_value(schema_for!(ExecRequest)).unwrap();
        assert!(s2["properties"]["command"].is_object());

        let s3 = serde_json::to_value(schema_for!(SpawnRequest)).unwrap();
        assert!(s3["properties"]["pipeStdin"].is_object());

        let s4 = serde_json::to_value(schema_for!(ExecOutput)).unwrap();
        assert!(s4["properties"]["stdoutTruncated"].is_object());

        let s5 = serde_json::to_value(schema_for!(VerifyResult)).unwrap();
        assert!(s5["properties"]["shellAvailable"].is_object());
    }
}
