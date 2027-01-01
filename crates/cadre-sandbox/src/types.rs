//! Core data contracts for OS confinement, network policies, timeouts, and execution requests.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Independent monotonic timeout axis tracked by `ThreeAxisTimeoutController`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeoutAxis {
    /// Resets whenever stdout or stderr emits bytes.
    Inactivity,
    /// Resets whenever meaningful progress is noted.
    Progress,
    /// Hard total wall-monotonic budget across the process lifetime.
    Total,
}

impl TimeoutAxis {
    /// Stable lowercase identifier for diagnostics and bindings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inactivity => "inactivity",
            Self::Progress => "progress",
            Self::Total => "total",
        }
    }
}

impl fmt::Display for TimeoutAxis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Three-axis monotonic timeout configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeoutPolicy {
    /// Hard total budget across the entire process lifetime.
    pub total: Option<Duration>,
    /// Monotonic inactivity budget resetting on any stdout/stderr output.
    pub inactivity: Option<Duration>,
    /// Monotonic progress budget resetting when meaningful progress is signaled.
    pub progress: Option<Duration>,
}

impl TimeoutPolicy {
    /// Construct a policy from millisecond values (non-positive values are ignored as `None`).
    pub fn from_millis(
        total_ms: Option<u64>,
        inactivity_ms: Option<u64>,
        progress_ms: Option<u64>,
    ) -> Self {
        let to_dur = |ms: Option<u64>| ms.filter(|&v| v > 0).map(Duration::from_millis);
        Self {
            total: to_dur(total_ms),
            inactivity: to_dur(inactivity_ms),
            progress: to_dur(progress_ms),
        }
    }

    /// Returns true if none of the three axes are configured with a positive duration.
    pub fn is_empty(&self) -> bool {
        let active = |d: Option<Duration>| d.is_some_and(|v| !v.is_zero());
        !active(self.total) && !active(self.inactivity) && !active(self.progress)
    }
}

/// Named loopback TCP listener pre-bound by the host and handed off into confinement.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LoopbackListener {
    /// Listener identifier (`^[A-Za-z][A-Za-z0-9_.-]{0,63}$`).
    pub name: String,
    /// Optional bind host; only `"127.0.0.1"` is accepted when specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl LoopbackListener {
    /// Create a named loopback listener bound on `127.0.0.1`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            host: Some("127.0.0.1".to_owned()),
        }
    }
}

/// Orthogonal network policy enforced for a confined invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum NetworkPolicy {
    /// All network access blocked, optionally permitting pre-bound loopback listeners.
    None {
        #[serde(default)]
        listeners: Vec<LoopbackListener>,
    },
    /// Isolated loopback-only network, optionally bridging explicit host `127.0.0.1` ports.
    Loopback {
        #[serde(default, rename = "forwardHostPorts")]
        forward_host_ports: Vec<u16>,
    },
    /// Outbound internet enabled, with explicit loopback access controls.
    Online {
        #[serde(default, rename = "allowedLoopbackPorts")]
        allowed_loopback_ports: Vec<u16>,
        #[serde(default, rename = "allowLocalLoopback")]
        allow_local_loopback: bool,
        #[serde(default)]
        listeners: Vec<LoopbackListener>,
    },
}

impl NetworkPolicy {
    /// Strictly offline network policy with no listeners.
    pub fn none() -> Self {
        Self::None {
            listeners: Vec::new(),
        }
    }

    /// Strictly offline network policy with pre-bound loopback listeners.
    pub fn none_with_listeners(listeners: Vec<LoopbackListener>) -> Self {
        Self::None { listeners }
    }

    /// Isolated loopback policy with no forwarded host ports.
    pub fn loopback() -> Self {
        Self::Loopback {
            forward_host_ports: Vec::new(),
        }
    }

    /// Isolated loopback policy forwarding specific host `127.0.0.1` ports.
    pub fn loopback_forwarding(forward_host_ports: Vec<u16>) -> Self {
        Self::Loopback { forward_host_ports }
    }

    /// Online network policy with default restricted loopback access.
    pub fn online() -> Self {
        Self::Online {
            allowed_loopback_ports: Vec::new(),
            allow_local_loopback: false,
            listeners: Vec::new(),
        }
    }

    /// Returns true iff this policy is `NetworkPolicy::Online`.
    pub const fn is_online(&self) -> bool {
        matches!(self, Self::Online { .. })
    }

    /// Returns true iff this policy is `NetworkPolicy::Loopback`.
    pub const fn is_loopback(&self) -> bool {
        matches!(self, Self::Loopback { .. })
    }

    /// Declared loopback listeners (empty for `Loopback` mode).
    pub fn listeners(&self) -> &[LoopbackListener] {
        match self {
            Self::None { listeners } | Self::Online { listeners, .. } => listeners,
            Self::Loopback { .. } => &[],
        }
    }

    /// Declared host ports to bridge into loopback mode (empty for non-`Loopback` modes).
    pub fn forward_host_ports(&self) -> &[u16] {
        match self {
            Self::Loopback { forward_host_ports } => forward_host_ports,
            Self::None { .. } | Self::Online { .. } => &[],
        }
    }
}

/// Active OS or container confinement mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMechanism {
    /// macOS `/usr/bin/sandbox-exec` (Seatbelt SBPL).
    Seatbelt,
    /// Linux `/usr/bin/bwrap` (bubblewrap namespaces).
    Bwrap,
    /// Windows `AppContainer` + Job Object.
    AppContainer,
    /// Docker container confinement (`feature = "docker"`).
    Docker,
    /// Explicit unconfined host execution (`SandboxMode::Disabled`).
    Direct,
}

impl SandboxMechanism {
    /// Stable lowercase mechanism name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Seatbelt => "seatbelt",
            Self::Bwrap => "bwrap",
            Self::AppContainer => "appcontainer",
            Self::Docker => "docker",
            Self::Direct => "direct",
        }
    }
}

impl fmt::Display for SandboxMechanism {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// High-level sandbox operating mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Select the native OS confinement driver for the current platform.
    #[default]
    Auto,
    /// Explicitly execute unconfined on the host via `DirectDriver`.
    Disabled,
}

/// Feature flags advertised by a `SandboxDriver`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    /// Whether `NetworkPolicy::Loopback` is supported.
    pub loopback: bool,
    /// Whether `NetworkPolicy::Loopback { forward_host_ports }` is accepted.
    #[serde(rename = "forwardHostPorts")]
    pub forward_host_ports: bool,
    /// Whether pre-bound loopback listener FD/handle handoff is supported.
    #[serde(rename = "loopbackListeners")]
    pub loopback_listeners: bool,
}

/// Result returned by `Sandbox::verify()` and `Sandbox::check_health()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfinementCheckResult {
    pub ok: bool,
    pub confined: bool,
    pub platform: String,
    pub mechanism: SandboxMechanism,
    pub capabilities: SandboxCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Controls shell invocation wrapping for a command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShellMode {
    /// Execute `command` directly with `args` (no shell).
    #[default]
    None,
    /// Execute `command` via the platform default shell (`/bin/sh` or `cmd.exe`).
    Default,
    /// Execute `command` via an explicit shell executable path.
    Custom(String),
}

/// Relative-path file seeded with mode `0o600` into per-invocation scratch `HOME`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchFile {
    pub relative_path: String,
    pub content: String,
}

impl ScratchFile {
    /// Create a scratch file entry seeded under per-invocation `HOME`.
    pub fn new(relative_path: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            relative_path: relative_path.into(),
            content: content.into(),
        }
    }
}

/// Standard output stream identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Request describing a confined subprocess to spawn via `Sandbox::spawn()`.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    /// Executable path/name or shell command string when `shell` is enabled.
    pub command: String,
    /// Arguments passed directly to `command` (ignored when `shell != ShellMode::None`).
    pub args: Vec<String>,
    /// Controls shell wrapping.
    pub shell: ShellMode,
    /// Working directory for the spawned process.
    pub cwd: PathBuf,
    /// Orthogonal network policy.
    pub network: NetworkPolicy,
    /// Explicit writable directory roots (`None` defaults to `[cwd]`; `Some(vec![])` is read-only).
    pub writable_roots: Option<Vec<PathBuf>>,
    /// Additional per-invocation read-only directory roots.
    pub readable_roots: Vec<PathBuf>,
    /// Unix directory strictly below a writable root allowed for `AF_UNIX` sockets.
    pub unix_socket_dir: Option<PathBuf>,
    /// Environment overrides merged onto the confined baseline (`None` unsets a variable).
    pub env: BTreeMap<String, Option<String>>,
    /// Files seeded with mode `0o600` inside the per-invocation scratch `HOME`.
    pub scratch_files: Vec<ScratchFile>,
    /// Optional 3-axis monotonic timeout policy.
    pub timeout: Option<TimeoutPolicy>,
    /// Grace period between `SIGTERM` and `SIGKILL` during teardown (defaults to 1500ms).
    pub kill_grace: Option<Duration>,
}

impl SpawnRequest {
    /// Create a basic offline `SpawnRequest` with `cwd` as the sole writable root.
    pub fn new(command: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            shell: ShellMode::None,
            cwd: cwd.into(),
            network: NetworkPolicy::none(),
            writable_roots: None,
            readable_roots: Vec::new(),
            unix_socket_dir: None,
            env: BTreeMap::new(),
            scratch_files: Vec::new(),
            timeout: None,
            kill_grace: None,
        }
    }

    /// Set command arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Set the shell mode.
    pub fn shell(mut self, shell: ShellMode) -> Self {
        self.shell = shell;
        self
    }

    /// Set the network policy.
    pub fn network(mut self, network: NetworkPolicy) -> Self {
        self.network = network;
        self
    }

    /// Set explicit writable roots.
    pub fn writable_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.writable_roots = Some(roots.into_iter().map(Into::into).collect());
        self
    }

    /// Set additional readable roots.
    pub fn readable_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.readable_roots = roots.into_iter().map(Into::into).collect();
        self
    }

    /// Set the `AF_UNIX` socket directory.
    pub fn unix_socket_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.unix_socket_dir = Some(dir.into());
        self
    }

    /// Insert or override an environment variable.
    pub fn env_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), Some(value.into()));
        self
    }

    /// Explicitly unset an environment variable from the confined baseline.
    pub fn unset_env(mut self, key: impl Into<String>) -> Self {
        self.env.insert(key.into(), None);
        self
    }

    /// Add a `0o600` scratch file seeded inside scratch `HOME`.
    pub fn scratch_file(
        mut self,
        relative_path: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        self.scratch_files
            .push(ScratchFile::new(relative_path, content));
        self
    }

    /// Set the 3-axis timeout policy.
    pub fn timeout(mut self, timeout: TimeoutPolicy) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Request for one-shot buffered execution built on top of `Sandbox::spawn()`.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    /// Underlying spawn configuration.
    pub spawn: SpawnRequest,
    /// Optional bytes written to child stdin before closing stdin.
    pub stdin: Option<Vec<u8>>,
    /// Maximum bytes retained per stream (`stdout` and `stderr` independently).
    pub max_buffer: Option<usize>,
}

impl ExecRequest {
    /// Create an `ExecRequest` from a `SpawnRequest`.
    pub fn from_spawn(spawn: SpawnRequest) -> Self {
        Self {
            spawn,
            stdin: None,
            max_buffer: None,
        }
    }

    /// Convenience constructor matching `SpawnRequest::new`.
    pub fn new(command: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self::from_spawn(SpawnRequest::new(command, cwd))
    }

    /// Attach UTF-8 stdin payload to write before closing stdin.
    pub fn stdin_str(mut self, input: impl Into<String>) -> Self {
        self.stdin = Some(input.into().into_bytes());
        self
    }

    /// Attach raw stdin bytes to write before closing stdin.
    pub fn stdin_bytes(mut self, input: Vec<u8>) -> Self {
        self.stdin = Some(input);
        self
    }

    /// Bound buffered stdout/stderr capture per stream.
    pub fn max_buffer(mut self, bytes: usize) -> Self {
        self.max_buffer = Some(bytes);
        self
    }
}

/// Outcome of a completed `Sandbox::exec()` or `ConfinedChild::wait_with_output()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_axis: Option<TimeoutAxis>,
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_policy_from_millis_ignores_zero() {
        let p = TimeoutPolicy::from_millis(Some(5000), Some(0), None);
        assert_eq!(p.total, Some(Duration::from_millis(5000)));
        assert_eq!(p.inactivity, None);
        assert_eq!(p.progress, None);
        assert!(!p.is_empty());
        assert!(TimeoutPolicy::default().is_empty());
    }

    #[test]
    fn network_policy_helpers_and_serde_tags() {
        let none = NetworkPolicy::none();
        assert!(!none.is_online());
        assert!(!none.is_loopback());
        let json = serde_json::to_string(&none).unwrap();
        assert!(json.contains(r#""mode":"none""#));

        let lb = NetworkPolicy::loopback_forwarding(vec![4000, 8080]);
        assert!(lb.is_loopback());
        assert_eq!(lb.forward_host_ports(), &[4000, 8080]);

        let online = NetworkPolicy::Online {
            allowed_loopback_ports: vec![9222],
            allow_local_loopback: true,
            listeners: vec![LoopbackListener::new("mcp")],
        };
        assert!(online.is_online());
        assert_eq!(online.listeners().len(), 1);
    }

    #[test]
    fn spawn_and_exec_request_builders() {
        let req = ExecRequest::from_spawn(
            SpawnRequest::new("echo", "/tmp")
                .args(["hello", "world"])
                .env_var("FOO", "bar")
                .unset_env("SECRET")
                .scratch_file(".netrc", "token"),
        )
        .stdin_str("input")
        .max_buffer(1024);

        assert_eq!(req.spawn.command, "echo");
        assert_eq!(req.spawn.args, vec!["hello", "world"]);
        assert_eq!(req.spawn.env.get("FOO"), Some(&Some("bar".to_owned())));
        assert_eq!(req.spawn.env.get("SECRET"), Some(&None));
        assert_eq!(req.spawn.scratch_files.len(), 1);
        assert_eq!(req.stdin.as_deref(), Some(b"input".as_slice()));
        assert_eq!(req.max_buffer, Some(1024));
    }
}
