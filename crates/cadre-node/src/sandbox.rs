//! N-API v3 bindings for `cadre-sandbox`.
//!
//! Exposes immutable `NativeSandbox`, streaming `NativeConfinedChild` (async chunk
//! pulling with zero synchronous Rust→JS callbacks), scoped `NativeProcessGroup`,
//! opt-in `ToolchainPreset` constructors, and `DockerSandboxDriver` configuration.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cadre_sandbox::{
    ConfinedChild, ConfinementCheckResult, DockerProbeCommand, DockerResourceLimits,
    DockerSandboxDriver, DockerSandboxDriverOptions, DockerUlimit, ExecResult, FsPolicy, FsRule,
    LoopbackListener, NetworkPolicy, OutputCaptureOptions, ProcessGroup, ProgressHandle, Sandbox,
    SandboxCapabilities, SandboxDriver, SandboxError, SandboxMode, SandboxOptions,
    SandboxOverrides, ScratchFile, ShellMode, SpawnRequest, TimeoutPolicy, ToolchainPreset,
    resolve_helper_path,
};
use napi::bindgen_prelude::Buffer;
use napi_derive::napi;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::cancel::NativeCancelToken;
use crate::error::encode_sandbox_error;

/// Chunk size used by `readStdoutChunk` / `readStderrChunk`.
const STREAM_READ_CHUNK_BYTES: usize = 64 * 1024;

/// Idle grace per read after child exit before treating a pipe held open by a
/// rogue descendant as EOF.
const POST_EXIT_READ_IDLE_GRACE: Duration = Duration::from_millis(100);

/// Hard upper bound on total post-exit draining so a grandchild trickling bytes
/// faster than [`POST_EXIT_READ_IDLE_GRACE`] cannot keep stream iteration open indefinitely.
const POST_EXIT_DRAIN_MAX: Duration = Duration::from_secs(1);

// ============================================================================
// Data transfer objects
// ============================================================================

/// Single filesystem access rule for [`NativeFsPolicy`].
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeFsRule {
    /// One of `"readOnly"`, `"readWrite"`, `"denyWrite"`, or `"defaultDenyParent"`.
    pub kind: String,
    /// Target path for this rule.
    pub path: String,
    /// Optional diagnostic label (used by `"denyWrite"`).
    pub label: Option<String>,
}

/// Unified filesystem policy passed into [`NativeSandbox`].
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeFsPolicy {
    pub rules: Vec<NativeFsRule>,
}

/// Composable opt-in toolchain preset.
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeToolchainPreset {
    pub name: String,
    pub extra_read_roots: Vec<String>,
    pub extra_path: Vec<String>,
    pub env: HashMap<String, String>,
    pub cargo_offline_registry: bool,
}

/// Named loopback TCP listener specification.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeLoopbackListener {
    pub name: String,
    pub host: Option<String>,
}

/// Orthogonal network policy (`"none"`, `"loopback"`, or `"online"`).
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeNetworkPolicy {
    /// One of `"none"`, `"loopback"`, or `"online"`.
    pub mode: String,
    pub listeners: Option<Vec<NativeLoopbackListener>>,
    pub forward_host_ports: Option<Vec<u32>>,
    pub allowed_loopback_ports: Option<Vec<u32>>,
    pub allow_local_loopback: Option<bool>,
}

/// Three-axis monotonic timeout configuration (milliseconds).
#[napi(object)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NativeTimeoutPolicy {
    pub total_ms: Option<f64>,
    pub inactivity_ms: Option<f64>,
    pub progress_ms: Option<f64>,
}

/// Container `ulimit` resource restriction.
#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct NativeDockerUlimit {
    #[napi(js_name = "type")]
    pub kind: String,
    pub soft: f64,
    pub hard: f64,
}

/// Optional Docker container resource caps.
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeDockerResourceLimits {
    pub cpu_shares: Option<f64>,
    pub memory_mb: Option<f64>,
    pub pids_limit: Option<f64>,
    pub ulimits: Option<Vec<NativeDockerUlimit>>,
}

/// Configuration for [`DockerSandboxDriver`].
#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct NativeDockerDriverOptions {
    pub image: String,
    pub docker_command: Option<String>,
    pub resources: Option<NativeDockerResourceLimits>,
    pub extra_run_args: Option<Vec<String>>,
    /// Optional explicit container runtime binary for `verify()` (e.g. `"sh"`, `"python3"`, `"node"`).
    /// When omitted, container auto-fallback (`sh` -> `python3` -> `node`) is used.
    pub probe_runtime: Option<String>,
}

/// Configuration for constructing a [`NativeSandbox`].
#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct NativeSandboxOptions {
    /// `"auto"` (default) or `"disabled"`.
    pub mode: Option<String>,
    /// Optional Docker driver configuration (overrides `mode`).
    pub docker: Option<NativeDockerDriverOptions>,
    /// Unified filesystem policy.
    pub fs_policy: Option<NativeFsPolicy>,
    /// Base directory for per-invocation scratch `HOME`/`TMPDIR`/`XDG_*`.
    pub scratch_base_dir: String,
    /// Loopback TCP ports allowed under `NetworkPolicy::Online`.
    pub allowed_loopback_ports: Option<Vec<u32>>,
    /// Additional read-only roots.
    pub extra_read_roots: Option<Vec<String>>,
    /// Additional `PATH` entries prepended for confined commands.
    pub extra_path: Option<Vec<String>>,
    /// Opt-in toolchain presets (never applied implicitly).
    pub presets: Option<Vec<NativeToolchainPreset>>,
    /// Explicit path to `cadre-helper`.
    pub helper_path: Option<String>,
}

/// Incremental overrides passed to [`NativeSandbox::derive`].
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeSandboxOverrides {
    pub fs_policy: Option<NativeFsPolicy>,
    pub allowed_loopback_ports: Option<Vec<u32>>,
    pub extra_read_roots: Option<Vec<String>>,
    pub extra_path: Option<Vec<String>>,
    pub presets: Option<Vec<NativeToolchainPreset>>,
    pub helper_path: Option<String>,
}

/// Relative-path file seeded with mode `0o600` into scratch `HOME`.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeScratchFile {
    pub relative_path: String,
    pub content: String,
}

/// Request describing a confined subprocess to launch via [`NativeSandbox::spawn`].
#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct NativeSpawnRequest {
    pub command: String,
    pub args: Option<Vec<String>>,
    /// When true, wrap command in platform default shell (or `shell_path` when set).
    pub shell: Option<bool>,
    /// Optional explicit shell executable path (implies shell wrapping).
    pub shell_path: Option<String>,
    pub cwd: String,
    pub network: Option<NativeNetworkPolicy>,
    pub writable_roots: Option<Vec<String>>,
    pub readable_roots: Option<Vec<String>>,
    pub unix_socket_dir: Option<String>,
    /// Environment variable overrides (`null` explicitly unsets a variable).
    pub env: Option<HashMap<String, Option<String>>>,
    pub scratch_files: Option<Vec<NativeScratchFile>>,
    pub timeout: Option<NativeTimeoutPolicy>,
    pub kill_grace_ms: Option<f64>,
}

/// Request describing a one-shot buffered execution via [`NativeSandbox::exec`].
#[napi(object)]
pub struct NativeExecRequest {
    pub spawn: NativeSpawnRequest,
    pub stdin: Option<Buffer>,
    pub max_buffer: Option<u32>,
}

impl std::fmt::Debug for NativeExecRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeExecRequest")
            .field("spawn", &self.spawn)
            .field("stdin_len", &self.stdin.as_ref().map(|b| b.len()))
            .field("max_buffer", &self.max_buffer)
            .finish()
    }
}

/// Feature flags advertised by the active sandbox driver.
#[napi(object)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeSandboxCapabilities {
    pub loopback: bool,
    pub forward_host_ports: bool,
    pub loopback_listeners: bool,
}

/// Result returned by `verify()` and `checkHealth()`.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeConfinementCheckResult {
    pub ok: bool,
    pub confined: bool,
    pub platform: String,
    pub mechanism: String,
    pub capabilities: NativeSandboxCapabilities,
    pub reason: Option<String>,
}

/// Result returned by `exec()` and `NativeConfinedChild::wait()`.
#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct NativeExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: f64,
    pub timed_out: bool,
    pub timeout_axis: Option<String>,
    pub cancelled: bool,
    pub cancel_reason: Option<String>,
    pub signal: Option<String>,
}

// ============================================================================
// Conversion helpers
// ============================================================================

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn parse_non_negative_u64(val: f64, field: &str) -> Result<u64, SandboxError> {
    if !val.is_finite() || val < 0.0 || val > 9_007_199_254_740_991.0 {
        return Err(SandboxError::PolicyDenied(format!(
            "invalid {field}: expected finite non-negative integer, got {val}"
        )));
    }
    Ok(val.trunc() as u64)
}

fn parse_optional_ms(val: Option<f64>, field: &str) -> Result<Option<u64>, SandboxError> {
    match val {
        None => Ok(None),
        Some(v) => {
            let parsed = parse_non_negative_u64(v, field)?;
            Ok((parsed > 0).then_some(parsed))
        }
    }
}

fn parse_ports(ports: &[u32], field: &str) -> Result<Vec<u16>, SandboxError> {
    let mut out = Vec::with_capacity(ports.len());
    for &p in ports {
        let port = u16::try_from(p).ok().filter(|&v| v > 0).ok_or_else(|| {
            SandboxError::PolicyDenied(format!("invalid port in {field}: {p} (expected 1..=65535)"))
        })?;
        out.push(port);
    }
    Ok(out)
}

fn convert_fs_policy(policy: &NativeFsPolicy) -> Result<FsPolicy, SandboxError> {
    let mut out = FsPolicy::new();
    for rule in &policy.rules {
        let fs_rule = match rule.kind.as_str() {
            "readOnly" => FsRule::ReadOnly(PathBuf::from(&rule.path)),
            "readWrite" => FsRule::ReadWrite(PathBuf::from(&rule.path)),
            "denyWrite" => FsRule::DenyWrite {
                path: PathBuf::from(&rule.path),
                label: rule.label.clone(),
            },
            "defaultDenyParent" => FsRule::DefaultDenyParent(PathBuf::from(&rule.path)),
            other => {
                return Err(SandboxError::PolicyDenied(format!(
                    "unknown FsRule kind: {other:?}"
                )));
            }
        };
        out.rules.push(fs_rule);
    }
    Ok(out)
}

fn preset_to_native(preset: &ToolchainPreset) -> NativeToolchainPreset {
    NativeToolchainPreset {
        name: preset.name.clone(),
        extra_read_roots: preset
            .extra_read_roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        extra_path: preset
            .extra_path
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        env: preset
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        cargo_offline_registry: preset.cargo_offline_registry,
    }
}

fn preset_from_native(preset: &NativeToolchainPreset) -> ToolchainPreset {
    ToolchainPreset {
        name: preset.name.clone(),
        extra_read_roots: preset.extra_read_roots.iter().map(PathBuf::from).collect(),
        extra_path: preset.extra_path.iter().map(PathBuf::from).collect(),
        env: preset
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        cargo_offline_registry: preset.cargo_offline_registry,
    }
}

fn convert_network_policy(
    policy: Option<&NativeNetworkPolicy>,
) -> Result<NetworkPolicy, SandboxError> {
    let Some(net) = policy else {
        return Ok(NetworkPolicy::none());
    };
    let listeners = net
        .listeners
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|l| LoopbackListener {
            name: l.name.clone(),
            host: l.host.clone(),
        })
        .collect();

    match net.mode.as_str() {
        "none" => Ok(NetworkPolicy::None { listeners }),
        "loopback" => {
            let forward_host_ports = parse_ports(
                net.forward_host_ports.as_deref().unwrap_or(&[]),
                "network.forwardHostPorts",
            )?;
            Ok(NetworkPolicy::Loopback { forward_host_ports })
        }
        "online" => {
            let allowed_loopback_ports = parse_ports(
                net.allowed_loopback_ports.as_deref().unwrap_or(&[]),
                "network.allowedLoopbackPorts",
            )?;
            Ok(NetworkPolicy::Online {
                allowed_loopback_ports,
                allow_local_loopback: net.allow_local_loopback.unwrap_or(false),
                listeners,
            })
        }
        other => Err(SandboxError::PolicyDenied(format!(
            "unknown NetworkPolicy mode: {other:?} (expected \"none\", \"loopback\", or \"online\")"
        ))),
    }
}

fn convert_timeout_policy(
    policy: Option<NativeTimeoutPolicy>,
) -> Result<Option<TimeoutPolicy>, SandboxError> {
    let Some(t) = policy else {
        return Ok(None);
    };
    let total_ms = parse_optional_ms(t.total_ms, "timeout.totalMs")?;
    let inactivity_ms = parse_optional_ms(t.inactivity_ms, "timeout.inactivityMs")?;
    let progress_ms = parse_optional_ms(t.progress_ms, "timeout.progressMs")?;
    let converted = TimeoutPolicy::from_millis(total_ms, inactivity_ms, progress_ms);
    if converted.is_empty() {
        Ok(None)
    } else {
        Ok(Some(converted))
    }
}

fn build_docker_driver(
    opts: &NativeDockerDriverOptions,
) -> Result<DockerSandboxDriver, SandboxError> {
    let mut builder = DockerSandboxDriverOptions::new(opts.image.clone());
    if let Some(ref cmd) = opts.docker_command {
        builder = builder.docker_command(cmd.clone());
    }
    if let Some(ref res) = opts.resources {
        let mut ulimits = Vec::new();
        if let Some(ref list) = res.ulimits {
            for u in list {
                let soft = parse_non_negative_u64(u.soft, "docker.resources.ulimits.soft")?;
                let hard = parse_non_negative_u64(u.hard, "docker.resources.ulimits.hard")?;
                ulimits.push(DockerUlimit {
                    kind: u.kind.clone(),
                    soft,
                    hard,
                });
            }
        }
        builder = builder.resources(DockerResourceLimits {
            cpu_shares: parse_optional_ms(res.cpu_shares, "docker.resources.cpuShares")?,
            memory_mb: parse_optional_ms(res.memory_mb, "docker.resources.memoryMb")?,
            pids_limit: parse_optional_ms(res.pids_limit, "docker.resources.pidsLimit")?,
            ulimits,
        });
    }
    if let Some(ref extra) = opts.extra_run_args {
        builder = builder.extra_run_args(extra.iter().cloned());
    }
    if let Some(ref rt) = opts.probe_runtime {
        let trimmed = rt.trim();
        if !trimmed.is_empty() {
            builder = builder.probe_command(DockerProbeCommand::Runtime(trimmed.to_owned()));
        }
    }
    DockerSandboxDriver::new(builder)
}

fn convert_mode(mode: Option<&str>) -> Result<SandboxMode, SandboxError> {
    match mode {
        None | Some("auto") => Ok(SandboxMode::Auto),
        Some("disabled") => Ok(SandboxMode::Disabled),
        Some(other) => Err(SandboxError::PolicyDenied(format!(
            "unknown SandboxMode: {other:?} (expected \"auto\" or \"disabled\")"
        ))),
    }
}

fn convert_spawn_request(req: &NativeSpawnRequest) -> Result<SpawnRequest, SandboxError> {
    let shell = if let Some(ref custom) = req.shell_path {
        if custom.trim().is_empty() {
            ShellMode::Default
        } else {
            ShellMode::Custom(custom.clone())
        }
    } else if req.shell.unwrap_or(false) {
        ShellMode::Default
    } else {
        ShellMode::None
    };

    let network = convert_network_policy(req.network.as_ref())?;
    let timeout = convert_timeout_policy(req.timeout)?;
    let kill_grace =
        parse_optional_ms(req.kill_grace_ms, "killGraceMs")?.map(Duration::from_millis);

    let mut env = BTreeMap::new();
    if let Some(ref map) = req.env {
        for (k, v) in map {
            env.insert(k.clone(), v.clone());
        }
    }

    let scratch_files = req
        .scratch_files
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|f| ScratchFile::new(f.relative_path.clone(), f.content.clone()))
        .collect();

    Ok(SpawnRequest {
        command: req.command.clone(),
        args: req.args.clone().unwrap_or_default(),
        shell,
        cwd: PathBuf::from(&req.cwd),
        network,
        writable_roots: req
            .writable_roots
            .as_ref()
            .map(|list| list.iter().map(PathBuf::from).collect()),
        readable_roots: req
            .readable_roots
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(PathBuf::from)
            .collect(),
        unix_socket_dir: req.unix_socket_dir.as_ref().map(PathBuf::from),
        env,
        scratch_files,
        timeout,
        kill_grace,
    })
}

const fn convert_capabilities(caps: SandboxCapabilities) -> NativeSandboxCapabilities {
    NativeSandboxCapabilities {
        loopback: caps.loopback,
        forward_host_ports: caps.forward_host_ports,
        loopback_listeners: caps.loopback_listeners,
    }
}

fn convert_check_result(res: ConfinementCheckResult) -> NativeConfinementCheckResult {
    NativeConfinementCheckResult {
        ok: res.ok,
        confined: res.confined,
        platform: res.platform,
        mechanism: res.mechanism.as_str().to_owned(),
        capabilities: convert_capabilities(res.capabilities),
        reason: res.reason,
    }
}

#[allow(clippy::cast_precision_loss)]
fn convert_exec_result(res: ExecResult) -> NativeExecResult {
    NativeExecResult {
        exit_code: res.exit_code,
        stdout: res.stdout,
        stderr: res.stderr,
        duration_ms: res.duration_ms as f64,
        timed_out: res.timed_out,
        timeout_axis: res.timeout_axis.map(|a| a.as_str().to_owned()),
        cancelled: res.cancelled,
        cancel_reason: res.cancel_reason,
        signal: res.signal,
    }
}

// ============================================================================
// Toolchain preset & helper path exports
// ============================================================================

/// Opt-in macOS Xcode / `CommandLineTools` SDK preset.
#[napi]
pub fn toolchain_preset_macos_sdk() -> NativeToolchainPreset {
    preset_to_native(&ToolchainPreset::macos_sdk())
}

/// Opt-in Rust / Cargo offline registry preset.
#[napi]
pub fn toolchain_preset_rust_cargo_offline() -> NativeToolchainPreset {
    preset_to_native(&ToolchainPreset::rust_cargo_offline())
}

/// Opt-in Node.js runtime prefix preset.
#[napi]
pub fn toolchain_preset_node() -> NativeToolchainPreset {
    preset_to_native(&ToolchainPreset::node())
}

/// Merge multiple toolchain presets into a single deduplicated preset.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn toolchain_preset_combine(presets: Vec<NativeToolchainPreset>) -> NativeToolchainPreset {
    let rust_presets: Vec<ToolchainPreset> = presets.iter().map(preset_from_native).collect();
    preset_to_native(&ToolchainPreset::combine(&rust_presets))
}

/// Resolve the `cadre-helper` binary path following CADRE's standard discovery order.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn resolve_sandbox_helper_path(explicit: Option<String>) -> napi::Result<String> {
    let path = resolve_helper_path(explicit.as_deref().map(std::path::Path::new))
        .map_err(|err| encode_sandbox_error(&err))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Validate [`NativeDockerDriverOptions`] eagerly using `cadre-sandbox`'s validator.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn validate_docker_driver_options(options: NativeDockerDriverOptions) -> napi::Result<()> {
    build_docker_driver(&options)
        .map(|_| ())
        .map_err(|err| encode_sandbox_error(&err))
}

// ============================================================================
// Scoped NativeProcessGroup
// ============================================================================

#[cfg(unix)]
fn terminate_external_pid(pid: u32) {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return;
    };
    if raw_pid <= 1 {
        return;
    }
    // SAFETY: Best-effort signal to an explicitly tracked process group or PID.
    unsafe {
        if libc::kill(-raw_pid, libc::SIGKILL) != 0 {
            let _ = libc::kill(raw_pid, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
fn terminate_external_pid(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    if pid == 0 {
        return;
    }
    // SAFETY: `OpenProcess`/`TerminateProcess`/`CloseHandle` with a valid Win32 PID.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 130);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn terminate_external_pid(_pid: u32) {}

/// Explicit scoped process group tracking both sandbox-spawned children and
/// explicitly registered external OS PIDs without process-global singletons.
#[napi]
#[derive(Debug, Clone, Default)]
pub struct NativeProcessGroup {
    inner: ProcessGroup,
    external_pids: Arc<Mutex<BTreeSet<u32>>>,
}

#[napi]
impl NativeProcessGroup {
    /// Create a new empty scoped process group.
    #[napi(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Track an external OS process ID inside this group.
    #[napi]
    pub fn track_pid(&self, pid: u32) -> napi::Result<()> {
        self.track_pid_inner(pid)
            .map_err(|e| encode_sandbox_error(&e))
    }

    /// Stop tracking an external OS process ID. Returns `true` if it was tracked.
    #[napi]
    pub fn untrack_pid(&self, pid: u32) -> bool {
        self.external_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&pid)
    }

    /// Number of currently tracked live sandbox children plus external PIDs.
    #[napi(getter)]
    pub fn tracked_count(&self) -> u32 {
        let ext = self
            .external_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        u32::try_from(self.inner.active_count().saturating_add(ext)).unwrap_or(u32::MAX)
    }

    /// Cancel and terminate all sandbox children and tracked external PIDs in this group.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn kill_all(&self, reason: Option<String>) {
        self.inner.kill_all(reason.as_deref());
        let pids: Vec<u32> = {
            let mut guard = self
                .external_pids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard).into_iter().collect()
        };
        for pid in pids {
            terminate_external_pid(pid);
        }
    }
}

impl NativeProcessGroup {
    pub(crate) fn clone_inner(&self) -> ProcessGroup {
        self.inner.clone()
    }

    fn track_pid_inner(&self, pid: u32) -> Result<(), SandboxError> {
        if pid <= 1 || pid == std::process::id() {
            return Err(SandboxError::PolicyDenied(format!(
                "refusing to track invalid, init, or self PID: {pid}"
            )));
        }
        self.external_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid);
        Ok(())
    }
}

// ============================================================================
// Streaming NativeConfinedChild
// ============================================================================

#[derive(Debug)]
struct PipeState<R> {
    reader: Option<R>,
    post_exit_deadline: Option<tokio::time::Instant>,
}

impl<R> PipeState<R> {
    fn new(reader: Option<R>) -> Self {
        Self {
            reader,
            post_exit_deadline: None,
        }
    }
}

async fn wait_until_exited(
    rx: &mut watch::Receiver<Option<std::result::Result<ExecResult, SandboxError>>>,
) {
    let _ = rx.wait_for(Option::is_some).await;
}

fn finish_pipe_read<R>(
    state: &mut PipeState<R>,
    progress: &ProgressHandle,
    mut buf: Vec<u8>,
    res: std::io::Result<usize>,
) -> Result<Option<Vec<u8>>, SandboxError> {
    match res {
        Ok(0) => {
            state.reader = None;
            Ok(None)
        }
        Ok(n) => {
            progress.note_activity();
            buf.truncate(n);
            Ok(Some(buf))
        }
        Err(err) => {
            state.reader = None;
            Err(SandboxError::ProcessFailed(format!(
                "failed reading child output stream: {err}"
            )))
        }
    }
}

async fn read_pipe_chunk_bytes<R: AsyncRead + Unpin>(
    pipe_slot: &Arc<AsyncMutex<PipeState<R>>>,
    progress: &ProgressHandle,
    wait_rx: &watch::Receiver<Option<std::result::Result<ExecResult, SandboxError>>>,
) -> Result<Option<Vec<u8>>, SandboxError> {
    let mut state = pipe_slot.lock().await;
    if state.reader.is_none() {
        return Ok(None);
    }

    let mut buf = vec![0u8; STREAM_READ_CHUNK_BYTES];
    let mut exited_rx = wait_rx.clone();

    if state.post_exit_deadline.is_none() && exited_rx.borrow().is_some() {
        state.post_exit_deadline = Some(tokio::time::Instant::now() + POST_EXIT_DRAIN_MAX);
    }

    let read_res = if let Some(hard_deadline) = state.post_exit_deadline {
        let now = tokio::time::Instant::now();
        if now >= hard_deadline {
            state.reader = None;
            return Ok(None);
        }
        let wait_for = hard_deadline
            .saturating_duration_since(now)
            .min(POST_EXIT_READ_IDLE_GRACE);
        let reader = state
            .reader
            .as_mut()
            .expect("pipe reader presence checked above");
        let Ok(res) = tokio::time::timeout(wait_for, reader.read(&mut buf)).await else {
            state.reader = None;
            return Ok(None);
        };
        res
    } else {
        let reader = state
            .reader
            .as_mut()
            .expect("pipe reader presence checked above");
        let exited_during_read = tokio::select! {
            biased;
            res = reader.read(&mut buf) => {
                return finish_pipe_read(&mut state, progress, buf, res);
            }
            () = wait_until_exited(&mut exited_rx) => true,
        };
        debug_assert!(exited_during_read);
        let hard_deadline = tokio::time::Instant::now() + POST_EXIT_DRAIN_MAX;
        state.post_exit_deadline = Some(hard_deadline);
        let wait_for = hard_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(POST_EXIT_READ_IDLE_GRACE);
        let reader = state
            .reader
            .as_mut()
            .expect("pipe reader presence checked above");
        let Ok(res) = tokio::time::timeout(wait_for, reader.read(&mut buf)).await else {
            state.reader = None;
            return Ok(None);
        };
        res
    };

    finish_pipe_read(&mut state, progress, buf, read_res)
}

async fn read_pipe_chunk<R: AsyncRead + Unpin>(
    pipe_slot: &Arc<AsyncMutex<PipeState<R>>>,
    progress: &ProgressHandle,
    wait_rx: &watch::Receiver<Option<std::result::Result<ExecResult, SandboxError>>>,
) -> napi::Result<Option<Buffer>> {
    match read_pipe_chunk_bytes(pipe_slot, progress, wait_rx).await {
        Ok(Some(bytes)) => Ok(Some(Buffer::from(bytes))),
        Ok(None) => Ok(None),
        Err(err) => Err(encode_sandbox_error(&err)),
    }
}

/// Live handle to a confined child process spawned via [`NativeSandbox::spawn`].
///
/// Uses pull-based async chunk reading (`readStdoutChunk` / `readStderrChunk`)
/// so the TypeScript facade exposes idiomatic `AsyncIterable<Buffer>` streams
/// with zero synchronous Rust->JS callbacks.
#[napi]
#[derive(Debug)]
pub struct NativeConfinedChild {
    pid: Option<u32>,
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    stdout: Arc<AsyncMutex<PipeState<ChildStdout>>>,
    stderr: Arc<AsyncMutex<PipeState<ChildStderr>>>,
    progress: ProgressHandle,
    exited: Arc<AtomicBool>,
    wait_rx: watch::Receiver<Option<std::result::Result<ExecResult, SandboxError>>>,
}

impl NativeConfinedChild {
    fn from_child(mut child: ConfinedChild, cancel_token: Option<&NativeCancelToken>) -> Self {
        let pid = child.pid();
        let progress = child.progress_handle();
        if let Some(tok) = cancel_token {
            tok.attach_sandbox_handle(progress.clone());
        }
        let stdin = Arc::new(AsyncMutex::new(child.take_stdin()));
        let stdout = Arc::new(AsyncMutex::new(PipeState::new(child.take_stdout())));
        let stderr = Arc::new(AsyncMutex::new(PipeState::new(child.take_stderr())));
        let exited = Arc::new(AtomicBool::new(false));
        let (wait_tx, wait_rx) = watch::channel(None);

        let exited_task = Arc::clone(&exited);
        tokio::spawn(async move {
            let outcome = child.wait().await;
            exited_task.store(true, Ordering::SeqCst);
            let _ = wait_tx.send(Some(outcome));
        });

        Self {
            pid,
            stdin,
            stdout,
            stderr,
            progress,
            exited,
            wait_rx,
        }
    }
}

impl Drop for NativeConfinedChild {
    fn drop(&mut self) {
        if !self.exited.load(Ordering::SeqCst) {
            self.progress
                .cancel(Some("confined child handle dropped".to_owned()));
        }
    }
}

#[napi]
impl NativeConfinedChild {
    /// OS process identifier of the child, if available.
    #[napi(getter)]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Write raw bytes to the child's `stdin` pipe.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn write_stdin(&self, chunk: Buffer) -> napi::Result<()> {
        let bytes: Vec<u8> = chunk.as_ref().to_vec();
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(encode_sandbox_error(&SandboxError::ProcessFailed(
                "cannot write to closed child stdin".to_owned(),
            )));
        };
        stdin.write_all(&bytes).await.map_err(|err| {
            encode_sandbox_error(&SandboxError::ProcessFailed(format!(
                "failed writing to child stdin: {err}"
            )))
        })?;
        stdin.flush().await.map_err(|err| {
            encode_sandbox_error(&SandboxError::ProcessFailed(format!(
                "failed flushing child stdin: {err}"
            )))
        })?;
        Ok(())
    }

    /// Close the child's `stdin` pipe so it observes EOF (idempotent).
    #[napi]
    pub async fn close_stdin(&self) -> napi::Result<()> {
        let mut guard = self.stdin.lock().await;
        if let Some(mut stdin) = guard.take() {
            let _ = stdin.shutdown().await;
        }
        Ok(())
    }

    /// Pull the next `stdout` chunk (`null` at EOF).
    #[napi]
    pub async fn read_stdout_chunk(&self) -> napi::Result<Option<Buffer>> {
        read_pipe_chunk(&self.stdout, &self.progress, &self.wait_rx).await
    }

    /// Pull the next `stderr` chunk (`null` at EOF).
    #[napi]
    pub async fn read_stderr_chunk(&self) -> napi::Result<Option<Buffer>> {
        read_pipe_chunk(&self.stderr, &self.progress, &self.wait_rx).await
    }

    /// Reset the monotonic progress timeout axis.
    #[napi]
    pub fn note_progress(&self) {
        self.progress.note_progress();
    }

    /// Reset the monotonic inactivity timeout axis.
    #[napi]
    pub fn note_activity(&self) {
        self.progress.note_activity();
    }

    /// Cooperatively cancel the running child process with an optional reason.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn cancel(&self, reason: Option<String>) {
        self.progress.cancel(reason);
    }

    /// Wait for the child to exit and return its [`NativeExecResult`].
    #[napi]
    pub async fn wait(&self) -> napi::Result<NativeExecResult> {
        let mut rx = self.wait_rx.clone();
        wait_until_exited(&mut rx).await;
        let outcome = rx.borrow().as_ref().cloned().ok_or_else(|| {
            encode_sandbox_error(&SandboxError::ProcessFailed(
                "child wait outcome unavailable".to_owned(),
            ))
        })?;
        match outcome {
            Ok(res) => Ok(convert_exec_result(res)),
            Err(err) => Err(encode_sandbox_error(&err)),
        }
    }
}

// ============================================================================
// Immutable NativeSandbox
// ============================================================================

/// Immutable OS/container confinement coordinator backed by `cadre-sandbox`.
#[napi]
#[derive(Debug, Clone)]
pub struct NativeSandbox {
    inner: Sandbox,
}

impl NativeSandbox {
    /// Clone the underlying immutable [`Sandbox`] handle (cheap `Arc` clone).
    pub(crate) fn clone_inner(&self) -> Sandbox {
        self.inner.clone()
    }
}

#[napi]
impl NativeSandbox {
    /// Construct a new immutable [`NativeSandbox`].
    #[napi(constructor)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        options: NativeSandboxOptions,
        process_group: Option<&NativeProcessGroup>,
    ) -> napi::Result<NativeSandbox> {
        let mut rust_opts = SandboxOptions::new(PathBuf::from(&options.scratch_base_dir));
        rust_opts = rust_opts
            .mode(convert_mode(options.mode.as_deref()).map_err(|e| encode_sandbox_error(&e))?);

        if let Some(ref docker_opts) = options.docker {
            let driver = build_docker_driver(docker_opts).map_err(|e| encode_sandbox_error(&e))?;
            let arc_driver: Arc<dyn SandboxDriver> = Arc::new(driver);
            rust_opts = rust_opts.driver(arc_driver);
        }

        if let Some(ref policy) = options.fs_policy {
            let converted = convert_fs_policy(policy).map_err(|e| encode_sandbox_error(&e))?;
            rust_opts = rust_opts.fs_policy(converted);
        }

        if let Some(ref ports) = options.allowed_loopback_ports {
            let parsed =
                parse_ports(ports, "allowedLoopbackPorts").map_err(|e| encode_sandbox_error(&e))?;
            rust_opts = rust_opts.allowed_loopback_ports(parsed);
        }

        if let Some(ref roots) = options.extra_read_roots {
            rust_opts = rust_opts.extra_read_roots(roots.iter().map(PathBuf::from));
        }

        if let Some(ref extra_path) = options.extra_path {
            rust_opts = rust_opts.extra_path(extra_path.iter().map(PathBuf::from));
        }

        if let Some(ref presets) = options.presets {
            rust_opts = rust_opts.presets(presets.iter().map(preset_from_native));
        }

        if let Some(ref helper) = options.helper_path
            && !helper.trim().is_empty()
        {
            rust_opts = rust_opts.helper_path(PathBuf::from(helper));
        }

        if let Some(group) = process_group {
            rust_opts = rust_opts.process_group(group.clone_inner());
        }

        let inner = Sandbox::new(rust_opts).map_err(|e| encode_sandbox_error(&e))?;
        Ok(Self { inner })
    }

    /// Derive a new immutable [`NativeSandbox`] with incremental overrides sharing
    /// the underlying driver lock-free.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn derive(
        &self,
        overrides: NativeSandboxOverrides,
        process_group: Option<&NativeProcessGroup>,
    ) -> napi::Result<NativeSandbox> {
        let fs_policy = match overrides.fs_policy {
            Some(ref policy) => convert_fs_policy(policy).map_err(|e| encode_sandbox_error(&e))?,
            None => FsPolicy::new(),
        };
        let allowed_loopback_ports = match overrides.allowed_loopback_ports {
            Some(ref ports) => {
                parse_ports(ports, "allowedLoopbackPorts").map_err(|e| encode_sandbox_error(&e))?
            }
            None => Vec::new(),
        };
        let rust_overrides = SandboxOverrides {
            fs_policy,
            allowed_loopback_ports,
            extra_read_roots: overrides
                .extra_read_roots
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            extra_path: overrides
                .extra_path
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            presets: overrides
                .presets
                .unwrap_or_default()
                .iter()
                .map(preset_from_native)
                .collect(),
            helper_path: overrides
                .helper_path
                .filter(|h| !h.trim().is_empty())
                .map(PathBuf::from),
            process_group: process_group.map(NativeProcessGroup::clone_inner),
        };
        Ok(Self {
            inner: self.inner.derive(rust_overrides),
        })
    }

    /// Active confinement mechanism (`"seatbelt"`, `"bwrap"`, `"appcontainer"`, `"docker"`, or `"direct"`).
    #[napi(getter)]
    pub fn mechanism(&self) -> String {
        self.inner.mechanism().as_str().to_owned()
    }

    /// Whether the active driver enforces OS or container confinement.
    #[napi(getter)]
    pub fn confined(&self) -> bool {
        self.inner.confined()
    }

    /// Feature capabilities advertised by the active driver.
    #[napi(getter)]
    pub fn capabilities(&self) -> NativeSandboxCapabilities {
        convert_capabilities(self.inner.capabilities())
    }

    /// Resolve the `cadre-helper` executable path using this sandbox's configuration.
    #[napi]
    pub fn resolve_helper_path(&self) -> napi::Result<String> {
        self.inner
            .resolve_helper()
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| encode_sandbox_error(&e))
    }

    /// Behaviorally verify confinement (write-allowed, write-denied, offline network blocked).
    #[napi]
    pub async fn verify(&self) -> napi::Result<NativeConfinementCheckResult> {
        let res = self
            .inner
            .verify()
            .await
            .map_err(|e| encode_sandbox_error(&e))?;
        Ok(convert_check_result(res))
    }

    /// Non-throwing health check wrapping `verify()`.
    #[napi]
    pub async fn check_health(&self) -> NativeConfinementCheckResult {
        convert_check_result(self.inner.check_health().await)
    }

    /// Spawn a streaming confined child process.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn spawn(
        &self,
        request: NativeSpawnRequest,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<NativeConfinedChild> {
        let token_clone = cancel_token.cloned();
        if let Some(ref tok) = token_clone
            && tok.is_cancelled()
        {
            return Err(encode_sandbox_error(&SandboxError::Cancelled(
                tok.reason().unwrap_or_else(|| "cancelled".to_owned()),
            )));
        }

        let rust_req = convert_spawn_request(&request).map_err(|e| encode_sandbox_error(&e))?;
        let child = self
            .inner
            .spawn(rust_req)
            .await
            .map_err(|e| encode_sandbox_error(&e))?;
        Ok(NativeConfinedChild::from_child(child, token_clone.as_ref()))
    }

    /// Execute a command to completion with optional stdin payload, bounded tail capture,
    /// and cooperative cancellation via [`NativeCancelToken`].
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn exec(
        &self,
        request: NativeExecRequest,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<NativeExecResult> {
        let token_clone = cancel_token.cloned();
        if let Some(ref tok) = token_clone
            && tok.is_cancelled()
        {
            return Ok(NativeExecResult {
                exit_code: 130,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0.0,
                timed_out: false,
                timeout_axis: None,
                cancelled: true,
                cancel_reason: tok.reason(),
                signal: None,
            });
        }

        let rust_spawn =
            convert_spawn_request(&request.spawn).map_err(|e| encode_sandbox_error(&e))?;
        let stdin_bytes = request.stdin.map(|b| b.as_ref().to_vec());
        let max_buffer = request.max_buffer.map(|n| n as usize);

        let child = self
            .inner
            .spawn(rust_spawn)
            .await
            .map_err(|e| encode_sandbox_error(&e))?;
        if let Some(ref tok) = token_clone {
            tok.attach_sandbox_handle(child.progress_handle());
        }
        let result = child
            .wait_with_output(OutputCaptureOptions {
                stdin: stdin_bytes,
                max_buffer,
                is_progress: None,
                on_output: None,
            })
            .await
            .map_err(|e| encode_sandbox_error(&e))?;
        Ok(convert_exec_result(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_policy_conversion_maps_all_rule_variants_and_rejects_unknown() {
        let policy = NativeFsPolicy {
            rules: vec![
                NativeFsRule {
                    kind: "readOnly".into(),
                    path: "/opt/ro".into(),
                    label: None,
                },
                NativeFsRule {
                    kind: "readWrite".into(),
                    path: "/tmp/rw".into(),
                    label: None,
                },
                NativeFsRule {
                    kind: "denyWrite".into(),
                    path: "/Users/dev/.ssh".into(),
                    label: Some("SSH".into()),
                },
                NativeFsRule {
                    kind: "defaultDenyParent".into(),
                    path: "/tmp/parent".into(),
                    label: None,
                },
            ],
        };
        let converted = convert_fs_policy(&policy).unwrap();
        assert_eq!(converted.rules.len(), 4);
        assert!(matches!(converted.rules[0], FsRule::ReadOnly(_)));
        assert!(matches!(converted.rules[1], FsRule::ReadWrite(_)));
        assert!(matches!(
            converted.rules[2],
            FsRule::DenyWrite { label: Some(_), .. }
        ));
        assert!(matches!(converted.rules[3], FsRule::DefaultDenyParent(_)));

        let bad = NativeFsPolicy {
            rules: vec![NativeFsRule {
                kind: "bogus".into(),
                path: "/tmp".into(),
                label: None,
            }],
        };
        let err = convert_fs_policy(&bad).unwrap_err();
        assert_eq!(err.code(), "SANDBOX_POLICY_DENIED");
    }

    #[test]
    fn network_and_timeout_policy_conversions_validate_inputs() {
        let lb = convert_network_policy(Some(&NativeNetworkPolicy {
            mode: "loopback".into(),
            listeners: None,
            forward_host_ports: Some(vec![4000, 8080]),
            allowed_loopback_ports: None,
            allow_local_loopback: None,
        }))
        .unwrap();
        assert_eq!(lb.forward_host_ports(), &[4000, 8080]);

        let bad_port = convert_network_policy(Some(&NativeNetworkPolicy {
            mode: "loopback".into(),
            listeners: None,
            forward_host_ports: Some(vec![70_000]),
            allowed_loopback_ports: None,
            allow_local_loopback: None,
        }))
        .unwrap_err();
        assert_eq!(bad_port.code(), "SANDBOX_POLICY_DENIED");

        let timeout = convert_timeout_policy(Some(NativeTimeoutPolicy {
            total_ms: Some(5000.0),
            inactivity_ms: Some(0.0),
            progress_ms: Some(2500.0),
        }))
        .unwrap()
        .unwrap();
        assert_eq!(timeout.total, Some(Duration::from_millis(5000)));
        assert_eq!(timeout.inactivity, None);
        assert_eq!(timeout.progress, Some(Duration::from_millis(2500)));

        let bad_timeout = convert_timeout_policy(Some(NativeTimeoutPolicy {
            total_ms: Some(-10.0),
            inactivity_ms: None,
            progress_ms: None,
        }))
        .unwrap_err();
        assert_eq!(bad_timeout.code(), "SANDBOX_POLICY_DENIED");
    }

    #[test]
    fn docker_driver_validation_rejects_empty_image_and_accepts_valid_config() {
        let bad = build_docker_driver(&NativeDockerDriverOptions {
            image: "   ".into(),
            docker_command: None,
            resources: None,
            extra_run_args: None,
            probe_runtime: None,
        })
        .unwrap_err();
        assert_eq!(bad.code(), "SANDBOX_POLICY_DENIED");

        let ok = build_docker_driver(&NativeDockerDriverOptions {
            image: "node:26-slim".into(),
            docker_command: Some("docker".into()),
            resources: Some(NativeDockerResourceLimits {
                cpu_shares: Some(512.0),
                memory_mb: Some(1024.0),
                pids_limit: Some(128.0),
                ulimits: Some(vec![NativeDockerUlimit {
                    kind: "nofile".into(),
                    soft: 1024.0,
                    hard: 2048.0,
                }]),
            }),
            extra_run_args: Some(vec!["--read-only".into()]),
            probe_runtime: Some("sh".into()),
        });
        assert!(ok.is_ok());
    }

    #[test]
    fn process_group_tracks_and_untracks_external_pids() {
        let group = NativeProcessGroup::new();
        assert_eq!(group.tracked_count(), 0);
        // Pick an unused high PID only for tracking/untracking (do NOT kill it).
        group.track_pid_inner(999_999).unwrap();
        assert_eq!(group.tracked_count(), 1);
        assert!(group.untrack_pid(999_999));
        assert_eq!(group.tracked_count(), 0);
        assert!(!group.untrack_pid(999_999));

        // Self PID, 0, and PID 1 (init / POSIX kill(-1) broadcast) are rejected.
        assert_eq!(
            group.track_pid_inner(0).unwrap_err().code(),
            "SANDBOX_POLICY_DENIED"
        );
        assert_eq!(
            group.track_pid_inner(1).unwrap_err().code(),
            "SANDBOX_POLICY_DENIED"
        );
        assert_eq!(
            group
                .track_pid_inner(std::process::id())
                .unwrap_err()
                .code(),
            "SANDBOX_POLICY_DENIED"
        );
    }

    #[test]
    fn toolchain_presets_combine_cleanly() {
        let a = toolchain_preset_macos_sdk();
        let b = toolchain_preset_rust_cargo_offline();
        let c = toolchain_preset_node();
        let combined = toolchain_preset_combine(vec![a, b, c]);
        assert!(combined.cargo_offline_registry);
        assert!(combined.name.contains("rust_cargo_offline"));
    }

    fn dummy_exec_result() -> ExecResult {
        ExecResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            timed_out: false,
            timeout_axis: None,
            cancelled: false,
            cancel_reason: None,
            signal: None,
        }
    }

    #[tokio::test]
    async fn read_pipe_chunk_bounds_post_exit_trickle_to_drain_max() {
        use cadre_sandbox::ThreeAxisTimeoutController;

        let (mut writer, reader) = tokio::io::duplex(4096);
        let pipe = Arc::new(AsyncMutex::new(PipeState::new(Some(reader))));
        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        let progress = ctrl.handle();
        let (wait_tx, wait_rx) = watch::channel(None);

        // Simulate a grandchild holding stdout open and trickling bytes every 30ms
        // (faster than POST_EXIT_READ_IDLE_GRACE = 100ms) for 5 seconds.
        let trickle_task = tokio::spawn(async move {
            let _ = writer.write_all(b"initial\n").await;
            for _ in 0..150 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                if writer.write_all(b".").await.is_err() {
                    break;
                }
            }
        });

        // Read the initial chunk before exit.
        let first = read_pipe_chunk_bytes(&pipe, &progress, &wait_rx)
            .await
            .unwrap()
            .expect("expected initial chunk");
        assert!(first.starts_with(b"initial\n"));

        // Signal child exit while the grandchild keeps trickling.
        let exited_at = tokio::time::Instant::now();
        let _ = wait_tx.send(Some(Ok(dummy_exec_result())));

        let mut post_exit_bytes = Vec::new();
        while let Some(chunk) = read_pipe_chunk_bytes(&pipe, &progress, &wait_rx)
            .await
            .unwrap()
        {
            post_exit_bytes.extend_from_slice(&chunk);
        }

        let elapsed = exited_at.elapsed();
        trickle_task.abort();

        assert!(
            !post_exit_bytes.is_empty(),
            "should have drained some trickled bytes before POST_EXIT_DRAIN_MAX"
        );
        assert!(
            elapsed < Duration::from_millis(2_500),
            "post-exit trickle drain should be capped near POST_EXIT_DRAIN_MAX (1s), took {elapsed:?}"
        );
        // Subsequent reads stay closed (EOF).
        assert!(
            read_pipe_chunk_bytes(&pipe, &progress, &wait_rx)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn read_pipe_chunk_stops_after_idle_grace_when_grandchild_holds_pipe_silent() {
        use cadre_sandbox::ThreeAxisTimeoutController;

        let (_writer, reader) = tokio::io::duplex(1024);
        let pipe = Arc::new(AsyncMutex::new(PipeState::new(Some(reader))));
        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        let progress = ctrl.handle();
        let (wait_tx, wait_rx) = watch::channel(None);

        let started = tokio::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = wait_tx.send(Some(Ok(dummy_exec_result())));
        });

        let chunk = read_pipe_chunk_bytes(&pipe, &progress, &wait_rx)
            .await
            .unwrap();
        assert!(chunk.is_none());
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(600),
            "silent grandchild pipe should reach EOF near POST_EXIT_READ_IDLE_GRACE, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn read_pipe_chunk_drains_buffered_data_even_after_exit() {
        use cadre_sandbox::ThreeAxisTimeoutController;

        let (mut writer, reader) = tokio::io::duplex(1024);
        writer.write_all(b"buffered-before-exit").await.unwrap();
        drop(writer);

        let pipe = Arc::new(AsyncMutex::new(PipeState::new(Some(reader))));
        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        let progress = ctrl.handle();
        let (_wait_tx, wait_rx) = watch::channel(Some(Ok(dummy_exec_result())));

        let chunk = read_pipe_chunk_bytes(&pipe, &progress, &wait_rx)
            .await
            .unwrap()
            .expect("buffered data should be drained even after exit");
        assert_eq!(chunk, b"buffered-before-exit");
        assert!(
            read_pipe_chunk_bytes(&pipe, &progress, &wait_rx)
                .await
                .unwrap()
                .is_none()
        );
    }
}
