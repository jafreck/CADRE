//! `PyO3` bindings for `cadre-sandbox`.
//!
//! Exposes immutable `PySandbox`, streaming `PyConfinedChild` (pull-based chunk
//! reading releasing the GIL via `py.detach`), scoped `PyProcessGroup`,
//! `PyDockerSandboxDriver` validation, and opt-in `ToolchainPreset` constructors.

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
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::cancel::PyCancelToken;
use crate::error::encode_sandbox_error;
use crate::json::{json_to_py, py_to_json};
use crate::runtime;

/// Chunk size used by `read_stdout_chunk` / `read_stderr_chunk`.
const STREAM_READ_CHUNK_BYTES: usize = 64 * 1024;

/// Idle grace per read after child exit before treating a pipe held open by a
/// rogue descendant as EOF.
const POST_EXIT_READ_IDLE_GRACE: Duration = Duration::from_millis(100);

/// Hard upper bound on total post-exit draining.
const POST_EXIT_DRAIN_MAX: Duration = Duration::from_secs(1);

// ============================================================================
// Wire DTOs
// ============================================================================

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireFsRule {
    kind: String,
    path: String,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireFsPolicy {
    #[serde(default)]
    rules: Vec<WireFsRule>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireToolchainPreset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    extra_read_roots: Vec<String>,
    #[serde(default)]
    extra_path: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    cargo_offline_registry: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireLoopbackListener {
    name: String,
    #[serde(default)]
    host: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireNetworkPolicy {
    mode: String,
    #[serde(default)]
    listeners: Option<Vec<WireLoopbackListener>>,
    #[serde(default)]
    forward_host_ports: Option<Vec<u32>>,
    #[serde(default)]
    allowed_loopback_ports: Option<Vec<u32>>,
    #[serde(default)]
    allow_local_loopback: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)]
pub(crate) struct WireTimeoutPolicy {
    #[serde(default)]
    pub(crate) total_ms: Option<f64>,
    #[serde(default)]
    pub(crate) inactivity_ms: Option<f64>,
    #[serde(default)]
    pub(crate) progress_ms: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireDockerUlimit {
    #[serde(rename = "type", alias = "kind")]
    kind: String,
    soft: f64,
    hard: f64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireDockerResourceLimits {
    #[serde(default)]
    cpu_shares: Option<f64>,
    #[serde(default)]
    memory_mb: Option<f64>,
    #[serde(default)]
    pids_limit: Option<f64>,
    #[serde(default)]
    ulimits: Option<Vec<WireDockerUlimit>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireDockerDriverOptions {
    image: String,
    #[serde(default)]
    docker_command: Option<String>,
    #[serde(default)]
    resources: Option<WireDockerResourceLimits>,
    #[serde(default)]
    extra_run_args: Option<Vec<String>>,
    #[serde(default)]
    probe_runtime: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSandboxOptions {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    docker: Option<WireDockerDriverOptions>,
    #[serde(default)]
    fs_policy: Option<WireFsPolicy>,
    scratch_base_dir: String,
    #[serde(default)]
    allowed_loopback_ports: Option<Vec<u32>>,
    #[serde(default)]
    extra_read_roots: Option<Vec<String>>,
    #[serde(default)]
    extra_path: Option<Vec<String>>,
    #[serde(default)]
    presets: Option<Vec<WireToolchainPreset>>,
    #[serde(default)]
    helper_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSandboxOverrides {
    #[serde(default)]
    fs_policy: Option<WireFsPolicy>,
    #[serde(default)]
    allowed_loopback_ports: Option<Vec<u32>>,
    #[serde(default)]
    extra_read_roots: Option<Vec<String>>,
    #[serde(default)]
    extra_path: Option<Vec<String>>,
    #[serde(default)]
    presets: Option<Vec<WireToolchainPreset>>,
    #[serde(default)]
    helper_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireScratchFile {
    relative_path: String,
    content: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSpawnRequest {
    command: String,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    shell: Option<bool>,
    #[serde(default)]
    shell_path: Option<String>,
    cwd: String,
    #[serde(default)]
    network: Option<WireNetworkPolicy>,
    #[serde(default)]
    writable_roots: Option<Vec<String>>,
    #[serde(default)]
    readable_roots: Option<Vec<String>>,
    #[serde(default)]
    unix_socket_dir: Option<String>,
    #[serde(default)]
    env: Option<HashMap<String, Option<String>>>,
    #[serde(default)]
    scratch_files: Option<Vec<WireScratchFile>>,
    #[serde(default)]
    timeout: Option<WireTimeoutPolicy>,
    #[serde(default)]
    kill_grace_ms: Option<f64>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireSandboxCapabilities {
    loopback: bool,
    forward_host_ports: bool,
    loopback_listeners: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireConfinementCheckResult {
    ok: bool,
    confined: bool,
    platform: String,
    mechanism: String,
    capabilities: WireSandboxCapabilities,
    reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireExecResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    duration_ms: u64,
    timed_out: bool,
    timeout_axis: Option<String>,
    cancelled: bool,
    cancel_reason: Option<String>,
    signal: Option<String>,
}

// ============================================================================
// Conversion helpers
// ============================================================================

fn parse_wire<T: serde::de::DeserializeOwned>(
    obj: &Bound<'_, PyAny>,
    context: &str,
) -> Result<T, SandboxError> {
    let val = py_to_json(obj)
        .map_err(|e| SandboxError::PolicyDenied(format!("invalid {context}: {e}")))?;
    serde_json::from_value(val)
        .map_err(|e| SandboxError::PolicyDenied(format!("invalid {context}: {e}")))
}

fn to_py_wire<T: Serialize>(py: Python<'_>, value: &T) -> PyResult<Py<PyAny>> {
    let json = serde_json::to_value(value).map_err(|e| {
        encode_sandbox_error(&SandboxError::ProcessFailed(format!(
            "failed to serialize sandbox result: {e}"
        )))
    })?;
    Ok(json_to_py(py, &json)?.unbind())
}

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

fn convert_fs_policy(policy: &WireFsPolicy) -> Result<FsPolicy, SandboxError> {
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

fn preset_to_wire(preset: &ToolchainPreset) -> WireToolchainPreset {
    WireToolchainPreset {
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

fn preset_from_wire(preset: &WireToolchainPreset) -> ToolchainPreset {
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
    policy: Option<&WireNetworkPolicy>,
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
    policy: Option<WireTimeoutPolicy>,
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
    opts: &WireDockerDriverOptions,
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

fn convert_spawn_request(req: &WireSpawnRequest) -> Result<SpawnRequest, SandboxError> {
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

const fn convert_capabilities(caps: SandboxCapabilities) -> WireSandboxCapabilities {
    WireSandboxCapabilities {
        loopback: caps.loopback,
        forward_host_ports: caps.forward_host_ports,
        loopback_listeners: caps.loopback_listeners,
    }
}

fn convert_check_result(res: ConfinementCheckResult) -> WireConfinementCheckResult {
    WireConfinementCheckResult {
        ok: res.ok,
        confined: res.confined,
        platform: res.platform,
        mechanism: res.mechanism.as_str().to_owned(),
        capabilities: convert_capabilities(res.capabilities),
        reason: res.reason,
    }
}

fn convert_exec_result(res: ExecResult) -> WireExecResult {
    WireExecResult {
        exit_code: res.exit_code,
        stdout: res.stdout,
        stderr: res.stderr,
        duration_ms: res.duration_ms,
        timed_out: res.timed_out,
        timeout_axis: res.timeout_axis.map(|a| a.as_str().to_owned()),
        cancelled: res.cancelled,
        cancel_reason: res.cancel_reason,
        signal: res.signal,
    }
}

// ============================================================================
// Toolchain preset, helper path, and Docker driver validation exports
// ============================================================================

/// Opt-in macOS Xcode / `CommandLineTools` SDK preset.
#[pyfunction]
pub fn toolchain_preset_macos_sdk(py: Python<'_>) -> PyResult<Py<PyAny>> {
    to_py_wire(py, &preset_to_wire(&ToolchainPreset::macos_sdk()))
}

/// Opt-in Rust / Cargo offline registry preset.
#[pyfunction]
pub fn toolchain_preset_rust_cargo_offline(py: Python<'_>) -> PyResult<Py<PyAny>> {
    to_py_wire(py, &preset_to_wire(&ToolchainPreset::rust_cargo_offline()))
}

/// Opt-in Node.js runtime prefix preset.
#[pyfunction]
pub fn toolchain_preset_node(py: Python<'_>) -> PyResult<Py<PyAny>> {
    to_py_wire(py, &preset_to_wire(&ToolchainPreset::node()))
}

/// Merge multiple toolchain presets into a single deduplicated preset.
#[pyfunction]
pub fn toolchain_preset_combine(py: Python<'_>, presets: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let wire_list: Vec<WireToolchainPreset> =
        parse_wire(presets, "presets").map_err(|e| encode_sandbox_error(&e))?;
    let rust_presets: Vec<ToolchainPreset> = wire_list.iter().map(preset_from_wire).collect();
    to_py_wire(
        py,
        &preset_to_wire(&ToolchainPreset::combine(&rust_presets)),
    )
}

/// Resolve the `cadre-helper` binary path following CADRE's standard discovery order.
#[pyfunction]
#[pyo3(signature = (explicit=None))]
#[allow(clippy::needless_pass_by_value)]
pub fn resolve_sandbox_helper_path(explicit: Option<String>) -> PyResult<String> {
    let path = resolve_helper_path(explicit.as_deref().map(std::path::Path::new))
        .map_err(|err| encode_sandbox_error(&err))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Validate Docker driver options eagerly using `cadre-sandbox`'s validator.
#[pyfunction]
pub fn validate_docker_driver_options(options: &Bound<'_, PyAny>) -> PyResult<()> {
    let wire: WireDockerDriverOptions =
        parse_wire(options, "DockerDriverOptions").map_err(|e| encode_sandbox_error(&e))?;
    build_docker_driver(&wire)
        .map(|_| ())
        .map_err(|err| encode_sandbox_error(&err))
}

/// Validated Docker sandbox driver configuration wrapper.
#[pyclass(name = "PyDockerSandboxDriver", frozen)]
#[derive(Debug, Clone)]
pub struct PyDockerSandboxDriver {
    options: WireDockerDriverOptions,
}

#[pymethods]
impl PyDockerSandboxDriver {
    /// Construct and eagerly validate a Docker sandbox driver configuration.
    #[new]
    pub fn new(options: &Bound<'_, PyAny>) -> PyResult<Self> {
        let wire: WireDockerDriverOptions =
            parse_wire(options, "DockerDriverOptions").map_err(|e| encode_sandbox_error(&e))?;
        let _ = build_docker_driver(&wire).map_err(|e| encode_sandbox_error(&e))?;
        Ok(Self { options: wire })
    }

    /// Docker container image reference.
    #[getter]
    pub fn image(&self) -> String {
        self.options.image.clone()
    }

    /// Validated wire dictionary suitable for `PySandbox` options.
    pub fn to_options(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py_wire(py, &self.options)
    }

    /// Re-validate the driver configuration.
    pub fn validate(&self) -> PyResult<()> {
        build_docker_driver(&self.options)
            .map(|_| ())
            .map_err(|e| encode_sandbox_error(&e))
    }
}

// ============================================================================
// Scoped PyProcessGroup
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
#[pyclass(name = "PyProcessGroup", frozen)]
#[derive(Debug, Clone, Default)]
pub struct PyProcessGroup {
    inner: ProcessGroup,
    external_pids: Arc<Mutex<BTreeSet<u32>>>,
}

#[pymethods]
impl PyProcessGroup {
    /// Create a new empty scoped process group.
    #[new]
    pub fn new() -> Self {
        Self::default()
    }

    /// Track an external OS process ID inside this group.
    pub fn track_pid(&self, pid: i64) -> PyResult<()> {
        let Ok(uid) = u32::try_from(pid) else {
            return Err(encode_sandbox_error(&SandboxError::PolicyDenied(format!(
                "refusing to track invalid, init, or self PID: {pid}"
            ))));
        };
        if uid <= 1 || uid == std::process::id() {
            return Err(encode_sandbox_error(&SandboxError::PolicyDenied(format!(
                "refusing to track invalid, init, or self PID: {pid}"
            ))));
        }
        self.external_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(uid);
        Ok(())
    }

    /// Stop tracking an external OS process ID. Returns `True` if it was tracked.
    pub fn untrack_pid(&self, pid: i64) -> bool {
        let Ok(uid) = u32::try_from(pid) else {
            return false;
        };
        self.external_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&uid)
    }

    /// Number of currently tracked live sandbox children plus external PIDs.
    #[getter]
    pub fn tracked_count(&self) -> usize {
        let ext = self
            .external_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        self.inner.active_count().saturating_add(ext)
    }

    /// Cancel and terminate all sandbox children and tracked external PIDs in this group.
    #[pyo3(signature = (reason=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn kill_all(&self, py: Python<'_>, reason: Option<String>) {
        py.detach(|| {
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
        });
    }
}

impl PyProcessGroup {
    pub(crate) fn clone_inner(&self) -> ProcessGroup {
        self.inner.clone()
    }
}

// ============================================================================
// Streaming PyConfinedChild
// ============================================================================

#[derive(Debug)]
struct PipeState<R> {
    reader: Option<R>,
    post_exit_deadline: Option<tokio::time::Instant>,
}

impl<R> PipeState<R> {
    const fn new(reader: Option<R>) -> Self {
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

/// Live handle to a confined child process spawned via [`PySandbox::spawn`].
#[pyclass(name = "PyConfinedChild", frozen)]
#[derive(Debug)]
pub struct PyConfinedChild {
    pid: Option<u32>,
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    stdout: Arc<AsyncMutex<PipeState<ChildStdout>>>,
    stderr: Arc<AsyncMutex<PipeState<ChildStderr>>>,
    progress: ProgressHandle,
    exited: Arc<AtomicBool>,
    wait_rx: watch::Receiver<Option<std::result::Result<ExecResult, SandboxError>>>,
}

impl PyConfinedChild {
    fn from_child(mut child: ConfinedChild, cancel_token: Option<&PyCancelToken>) -> Self {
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
        runtime::runtime().spawn(async move {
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

impl Drop for PyConfinedChild {
    fn drop(&mut self) {
        if !self.exited.load(Ordering::SeqCst) {
            self.progress
                .cancel(Some("confined child handle dropped".to_owned()));
        }
    }
}

#[pymethods]
impl PyConfinedChild {
    /// OS process identifier of the child, if available.
    #[getter]
    pub const fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Write raw bytes to the child's `stdin` pipe (releases the GIL).
    pub fn write_stdin(&self, py: Python<'_>, chunk: &[u8]) -> PyResult<()> {
        let bytes = chunk.to_vec();
        let stdin = Arc::clone(&self.stdin);
        runtime::block_on(py, async move {
            let mut guard = stdin.lock().await;
            let Some(pipe) = guard.as_mut() else {
                return Err(SandboxError::ProcessFailed(
                    "cannot write to closed child stdin".to_owned(),
                ));
            };
            pipe.write_all(&bytes).await.map_err(|err| {
                SandboxError::ProcessFailed(format!("failed writing to child stdin: {err}"))
            })?;
            pipe.flush().await.map_err(|err| {
                SandboxError::ProcessFailed(format!("failed flushing child stdin: {err}"))
            })?;
            Ok(())
        })
        .map_err(|e| encode_sandbox_error(&e))
    }

    /// Close the child's `stdin` pipe so it observes EOF (idempotent, releases the GIL).
    pub fn close_stdin(&self, py: Python<'_>) {
        let stdin = Arc::clone(&self.stdin);
        runtime::block_on(py, async move {
            let mut guard = stdin.lock().await;
            if let Some(mut pipe) = guard.take() {
                let _ = pipe.shutdown().await;
            }
        });
    }

    /// Pull the next `stdout` chunk (`None` at EOF, releases the GIL).
    pub fn read_stdout_chunk(&self, py: Python<'_>) -> PyResult<Option<Py<PyBytes>>> {
        let pipe = Arc::clone(&self.stdout);
        let progress = self.progress.clone();
        let wait_rx = self.wait_rx.clone();
        let res = runtime::block_on(py, async move {
            read_pipe_chunk_bytes(&pipe, &progress, &wait_rx).await
        })
        .map_err(|e| encode_sandbox_error(&e))?;
        Ok(res.map(|bytes| PyBytes::new(py, &bytes).unbind()))
    }

    /// Pull the next `stderr` chunk (`None` at EOF, releases the GIL).
    pub fn read_stderr_chunk(&self, py: Python<'_>) -> PyResult<Option<Py<PyBytes>>> {
        let pipe = Arc::clone(&self.stderr);
        let progress = self.progress.clone();
        let wait_rx = self.wait_rx.clone();
        let res = runtime::block_on(py, async move {
            read_pipe_chunk_bytes(&pipe, &progress, &wait_rx).await
        })
        .map_err(|e| encode_sandbox_error(&e))?;
        Ok(res.map(|bytes| PyBytes::new(py, &bytes).unbind()))
    }

    /// Reset the monotonic progress timeout axis.
    pub fn note_progress(&self) {
        self.progress.note_progress();
    }

    /// Reset the monotonic inactivity timeout axis.
    pub fn note_activity(&self) {
        self.progress.note_activity();
    }

    /// Cooperatively cancel the running child process with an optional reason.
    #[pyo3(signature = (reason=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn cancel(&self, reason: Option<String>) {
        self.progress.cancel(reason);
    }

    /// Wait for the child to exit and return its result dictionary (releases the GIL).
    pub fn wait(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let mut rx = self.wait_rx.clone();
        let outcome = runtime::block_on(py, async move {
            wait_until_exited(&mut rx).await;
            rx.borrow().as_ref().cloned().ok_or_else(|| {
                SandboxError::ProcessFailed("child wait outcome unavailable".to_owned())
            })
        })
        .map_err(|e| encode_sandbox_error(&e))?;

        match outcome {
            Ok(res) => to_py_wire(py, &convert_exec_result(res)),
            Err(err) => Err(encode_sandbox_error(&err)),
        }
    }
}

// ============================================================================
// Immutable PySandbox
// ============================================================================

/// Immutable OS/container confinement coordinator backed by `cadre-sandbox`.
#[pyclass(name = "PySandbox", frozen)]
#[derive(Debug, Clone)]
pub struct PySandbox {
    inner: Sandbox,
}

impl PySandbox {
    /// Clone the underlying immutable [`Sandbox`] handle (cheap `Arc` clone).
    #[allow(dead_code)]
    pub(crate) fn clone_inner(&self) -> Sandbox {
        self.inner.clone()
    }
}

#[pymethods]
impl PySandbox {
    /// Construct a new immutable [`PySandbox`].
    #[new]
    #[pyo3(signature = (options, process_group=None))]
    pub fn new(
        options: &Bound<'_, PyAny>,
        process_group: Option<&PyProcessGroup>,
    ) -> PyResult<Self> {
        let wire: WireSandboxOptions =
            parse_wire(options, "SandboxOptions").map_err(|e| encode_sandbox_error(&e))?;
        let mut rust_opts = SandboxOptions::new(PathBuf::from(&wire.scratch_base_dir));
        rust_opts = rust_opts
            .mode(convert_mode(wire.mode.as_deref()).map_err(|e| encode_sandbox_error(&e))?);

        if let Some(ref docker_opts) = wire.docker {
            let driver = build_docker_driver(docker_opts).map_err(|e| encode_sandbox_error(&e))?;
            let arc_driver: Arc<dyn SandboxDriver> = Arc::new(driver);
            rust_opts = rust_opts.driver(arc_driver);
        }

        if let Some(ref policy) = wire.fs_policy {
            let converted = convert_fs_policy(policy).map_err(|e| encode_sandbox_error(&e))?;
            rust_opts = rust_opts.fs_policy(converted);
        }

        if let Some(ref ports) = wire.allowed_loopback_ports {
            let parsed =
                parse_ports(ports, "allowedLoopbackPorts").map_err(|e| encode_sandbox_error(&e))?;
            rust_opts = rust_opts.allowed_loopback_ports(parsed);
        }

        if let Some(ref roots) = wire.extra_read_roots {
            rust_opts = rust_opts.extra_read_roots(roots.iter().map(PathBuf::from));
        }

        if let Some(ref extra_path) = wire.extra_path {
            rust_opts = rust_opts.extra_path(extra_path.iter().map(PathBuf::from));
        }

        if let Some(ref presets) = wire.presets {
            rust_opts = rust_opts.presets(presets.iter().map(preset_from_wire));
        }

        if let Some(ref helper) = wire.helper_path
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

    /// Derive a new immutable [`PySandbox`] with incremental overrides sharing
    /// the underlying driver lock-free.
    #[pyo3(signature = (overrides, process_group=None))]
    pub fn derive(
        &self,
        overrides: &Bound<'_, PyAny>,
        process_group: Option<&PyProcessGroup>,
    ) -> PyResult<Self> {
        let wire: WireSandboxOverrides =
            parse_wire(overrides, "SandboxOverrides").map_err(|e| encode_sandbox_error(&e))?;
        let fs_policy = match wire.fs_policy {
            Some(ref policy) => convert_fs_policy(policy).map_err(|e| encode_sandbox_error(&e))?,
            None => FsPolicy::new(),
        };
        let allowed_loopback_ports = match wire.allowed_loopback_ports {
            Some(ref ports) => {
                parse_ports(ports, "allowedLoopbackPorts").map_err(|e| encode_sandbox_error(&e))?
            }
            None => Vec::new(),
        };
        let rust_overrides = SandboxOverrides {
            fs_policy,
            allowed_loopback_ports,
            extra_read_roots: wire
                .extra_read_roots
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            extra_path: wire
                .extra_path
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            presets: wire
                .presets
                .unwrap_or_default()
                .iter()
                .map(preset_from_wire)
                .collect(),
            helper_path: wire
                .helper_path
                .filter(|h| !h.trim().is_empty())
                .map(PathBuf::from),
            process_group: process_group.map(PyProcessGroup::clone_inner),
        };
        Ok(Self {
            inner: self.inner.derive(rust_overrides),
        })
    }

    /// Active confinement mechanism (`"seatbelt"`, `"bwrap"`, `"appcontainer"`, `"docker"`, or `"direct"`).
    #[getter]
    pub fn mechanism(&self) -> String {
        self.inner.mechanism().as_str().to_owned()
    }

    /// Whether the active driver enforces OS or container confinement.
    #[getter]
    pub fn confined(&self) -> bool {
        self.inner.confined()
    }

    /// Feature capabilities advertised by the active driver.
    #[getter]
    pub fn capabilities(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py_wire(py, &convert_capabilities(self.inner.capabilities()))
    }

    /// Resolve the `cadre-helper` executable path using this sandbox's configuration.
    pub fn resolve_helper_path(&self) -> PyResult<String> {
        self.inner
            .resolve_helper()
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| encode_sandbox_error(&e))
    }

    /// Behaviorally verify confinement (write-allowed, write-denied, offline network blocked).
    pub fn verify(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let inner = self.inner.clone();
        let res = runtime::block_on(py, async move { inner.verify().await })
            .map_err(|e| encode_sandbox_error(&e))?;
        to_py_wire(py, &convert_check_result(res))
    }

    /// Non-throwing health check wrapping `verify()`.
    pub fn check_health(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let inner = self.inner.clone();
        let res = runtime::block_on(py, async move { inner.check_health().await });
        to_py_wire(py, &convert_check_result(res))
    }

    /// Spawn a streaming confined child process (releases the GIL).
    #[pyo3(signature = (request, cancel_token=None))]
    pub fn spawn(
        &self,
        py: Python<'_>,
        request: &Bound<'_, PyAny>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<PyConfinedChild> {
        let token_clone = cancel_token.cloned();
        if let Some(ref tok) = token_clone
            && tok.is_cancelled()
        {
            return Err(encode_sandbox_error(&SandboxError::Cancelled(
                tok.reason().unwrap_or_else(|| "cancelled".to_owned()),
            )));
        }

        let wire: WireSpawnRequest =
            parse_wire(request, "SpawnRequest").map_err(|e| encode_sandbox_error(&e))?;
        let rust_req = convert_spawn_request(&wire).map_err(|e| encode_sandbox_error(&e))?;
        let inner = self.inner.clone();

        let child = runtime::block_on(py, async move { inner.spawn(rust_req).await })
            .map_err(|e| encode_sandbox_error(&e))?;
        Ok(PyConfinedChild::from_child(child, token_clone.as_ref()))
    }

    /// Execute a command to completion with optional stdin bytes, bounded tail capture,
    /// and cooperative cancellation (releases the GIL).
    #[pyo3(signature = (request, stdin=None, max_buffer=None, cancel_token=None))]
    pub fn exec(
        &self,
        py: Python<'_>,
        request: &Bound<'_, PyAny>,
        stdin: Option<&[u8]>,
        max_buffer: Option<usize>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<Py<PyAny>> {
        let token_clone = cancel_token.cloned();
        if let Some(ref tok) = token_clone
            && tok.is_cancelled()
        {
            return to_py_wire(
                py,
                &WireExecResult {
                    exit_code: 130,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: 0,
                    timed_out: false,
                    timeout_axis: None,
                    cancelled: true,
                    cancel_reason: tok.reason(),
                    signal: None,
                },
            );
        }

        let wire: WireSpawnRequest =
            parse_wire(request, "SpawnRequest").map_err(|e| encode_sandbox_error(&e))?;
        let rust_spawn = convert_spawn_request(&wire).map_err(|e| encode_sandbox_error(&e))?;
        let stdin_bytes = stdin.map(<[u8]>::to_vec);
        let inner = self.inner.clone();

        let result = runtime::block_on(py, async move {
            let child = inner.spawn(rust_spawn).await?;
            if let Some(ref tok) = token_clone {
                tok.attach_sandbox_handle(child.progress_handle());
            }
            child
                .wait_with_output(OutputCaptureOptions {
                    stdin: stdin_bytes,
                    max_buffer,
                    is_progress: None,
                    on_output: None,
                })
                .await
        })
        .map_err(|e| encode_sandbox_error(&e))?;

        to_py_wire(py, &convert_exec_result(result))
    }
}

/// Register sandbox classes and functions on the `_native` module.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PySandbox>()?;
    m.add_class::<PyConfinedChild>()?;
    m.add_class::<PyProcessGroup>()?;
    m.add_class::<PyDockerSandboxDriver>()?;
    m.add_function(wrap_pyfunction!(toolchain_preset_macos_sdk, m)?)?;
    m.add_function(wrap_pyfunction!(toolchain_preset_rust_cargo_offline, m)?)?;
    m.add_function(wrap_pyfunction!(toolchain_preset_node, m)?)?;
    m.add_function(wrap_pyfunction!(toolchain_preset_combine, m)?)?;
    m.add_function(wrap_pyfunction!(resolve_sandbox_helper_path, m)?)?;
    m.add_function(wrap_pyfunction!(validate_docker_driver_options, m)?)?;
    Ok(())
}
