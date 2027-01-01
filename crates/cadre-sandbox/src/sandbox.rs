//! Immutable top-level [`Sandbox`] coordinator with cheap lock-free [`Sandbox::derive()`],
//! `cadre-helper` discovery, `spawn()` / `exec()`, and behavioral `verify()` / `check_health()`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use uuid::Uuid;

#[cfg(windows)]
use crate::drivers::appcontainer::AppContainerDriver;
#[cfg(target_os = "linux")]
use crate::drivers::bwrap::BwrapDriver;
use crate::drivers::direct::DirectDriver;
#[cfg(target_os = "macos")]
use crate::drivers::seatbelt::SeatbeltDriver;
use crate::drivers::{
    PreparedSpawn, ProbeCommandBuilder, ProbeKind, ProbeStrategy, SandboxDriver,
    build_container_probe_command, is_executable_at,
};
use crate::error::SandboxError;
use crate::loopback::{validate_forward_host_ports, validate_loopback_listeners};
use crate::policy::{
    FsPolicy, PolicyResolveInput, ResolvedFsPolicy, normalize_lexical, resolve_executable_realpath,
    strip_verbatim_prefix, validate_scratch_files, validate_unix_socket_dir,
};
use crate::presets::{ToolchainPreset, host_home_dir, wire_cargo_offline_registry};
use crate::process::{ConfinedChild, OutputCaptureOptions, ProcessGroup, resolve_shell_command};
use crate::scratch::{
    ScratchGuard, build_confined_env, env_get, make_tree_removable, seed_scratch_files,
};
use crate::types::{
    ConfinementCheckResult, ExecRequest, ExecResult, NetworkPolicy, SandboxCapabilities,
    SandboxMechanism, SandboxMode, ShellMode, SpawnRequest, TimeoutPolicy,
};

/// Environment variable overriding `cadre-helper` discovery.
pub const CADRE_HELPER_PATH_ENV: &str = "CADRE_HELPER_PATH";

/// Platform binary name for `cadre-helper`.
pub const fn helper_binary_name() -> &'static str {
    if cfg!(windows) {
        "cadre-helper.exe"
    } else {
        "cadre-helper"
    }
}

/// Select the native OS confinement driver for the current host platform.
pub fn create_platform_sandbox_driver() -> Result<Arc<dyn SandboxDriver>, SandboxError> {
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(SeatbeltDriver::new()))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(BwrapDriver::new()))
    }
    #[cfg(windows)]
    {
        Ok(Arc::new(AppContainerDriver::new()))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err(SandboxError::DriverUnavailable(format!(
            "OS confinement is not supported on platform {}",
            std::env::consts::OS
        )))
    }
}

fn canonicalize_clean(path: &Path) -> PathBuf {
    strip_verbatim_prefix(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// Discover the `cadre-helper` executable following the documented priority order:
/// 1. explicit `helper_path` option
/// 2. `CADRE_HELPER_PATH` environment variable
/// 3. sibling executable next to the current binary (including cargo `target/<profile>/`)
/// 4. `PATH` lookup (`which`)
pub fn resolve_helper_path(explicit: Option<&Path>) -> Result<PathBuf, SandboxError> {
    let bin_name = helper_binary_name();

    if let Some(path) = explicit {
        if is_executable_at(path) {
            return Ok(canonicalize_clean(path));
        }
        return Err(SandboxError::HelperMissing(format!(
            "configured helper_path `{}` does not exist or is not executable",
            path.display()
        )));
    }

    if let Ok(env_val) = std::env::var(CADRE_HELPER_PATH_ENV) {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            let env_path = PathBuf::from(trimmed);
            if is_executable_at(&env_path) {
                return Ok(canonicalize_clean(&env_path));
            }
            return Err(SandboxError::HelperMissing(format!(
                "{CADRE_HELPER_PATH_ENV}=`{trimmed}` does not exist or is not executable"
            )));
        }
    }

    if let Ok(current_exe) = std::env::current_exe()
        && let Some(exe_dir) = current_exe.parent()
    {
        let sibling = exe_dir.join(bin_name);
        if is_executable_at(&sibling) {
            return Ok(canonicalize_clean(&sibling));
        }
        // When invoked from Cargo test directories (`target/<profile>/deps/<bin>` or
        // `target/<profile>/build/<pkg>/<hash>/out/<bin>`), check the profile directory.
        let in_cargo_subdir = exe_dir
            .file_name()
            .is_some_and(|n| n == "deps" || n == "out");
        if in_cargo_subdir {
            for ancestor in exe_dir.ancestors().skip(1).take(4) {
                let candidate = ancestor.join(bin_name);
                if is_executable_at(&candidate) {
                    return Ok(canonicalize_clean(&candidate));
                }
            }
        }
    }

    if let Ok(found) = which::which(bin_name) {
        return Ok(canonicalize_clean(&found));
    }

    Err(SandboxError::HelperMissing(format!(
        "could not locate `{bin_name}`; set SandboxOptions::helper_path, export {CADRE_HELPER_PATH_ENV}, \
         place `{bin_name}` beside the binary, or install via `cargo install cadre-helper`"
    )))
}

/// Configuration for constructing an immutable [`Sandbox`].
#[must_use]
#[derive(Debug, Clone)]
pub struct SandboxOptions {
    /// Confinement mode (`Auto` selects native OS driver; `Disabled` uses `DirectDriver`).
    pub mode: SandboxMode,
    /// Optional explicit driver overriding platform selection (e.g., `DockerSandboxDriver`).
    pub driver: Option<Arc<dyn SandboxDriver>>,
    /// Unified filesystem policy enforced on every invocation.
    pub fs_policy: FsPolicy,
    /// Base directory for per-invocation scratch dirs (`HOME`, `TMPDIR`, `XDG_*`).
    pub scratch_base_dir: PathBuf,
    /// Loopback TCP ports permitted under `NetworkPolicy::Online`.
    pub allowed_loopback_ports: Vec<u16>,
    /// Additional read-only roots granted to confined processes.
    pub extra_read_roots: Vec<PathBuf>,
    /// Additional `PATH` entries prepended for processes (supports leading `~/`).
    pub extra_path: Vec<PathBuf>,
    /// Opt-in composable toolchain presets (**never applied implicitly**).
    pub presets: Vec<ToolchainPreset>,
    /// Explicit path to `cadre-helper` binary (overrides `CADRE_HELPER_PATH` / sibling / `PATH`).
    pub helper_path: Option<PathBuf>,
    /// Optional explicit scoped [`ProcessGroup`] tracking all spawned children.
    pub process_group: Option<ProcessGroup>,
}

impl SandboxOptions {
    /// Create default confined options anchored at `scratch_base_dir` with zero implicit toolchains.
    pub fn new(scratch_base_dir: impl Into<PathBuf>) -> Self {
        Self {
            mode: SandboxMode::Auto,
            driver: None,
            fs_policy: FsPolicy::new(),
            scratch_base_dir: scratch_base_dir.into(),
            allowed_loopback_ports: Vec::new(),
            extra_read_roots: Vec::new(),
            extra_path: Vec::new(),
            presets: Vec::new(),
            helper_path: None,
            process_group: None,
        }
    }

    /// Set confinement mode (`Auto` or `Disabled`).
    pub fn mode(mut self, mode: SandboxMode) -> Self {
        self.mode = mode;
        self
    }

    /// Supply a custom [`SandboxDriver`] (e.g. `DockerSandboxDriver`).
    pub fn driver(mut self, driver: Arc<dyn SandboxDriver>) -> Self {
        self.driver = Some(driver);
        self
    }

    /// Set the unified [`FsPolicy`].
    pub fn fs_policy(mut self, policy: FsPolicy) -> Self {
        self.fs_policy = policy;
        self
    }

    /// Add loopback TCP ports allowed under `NetworkPolicy::Online`.
    pub fn allowed_loopback_ports<I>(mut self, ports: I) -> Self
    where
        I: IntoIterator<Item = u16>,
    {
        self.allowed_loopback_ports = ports.into_iter().filter(|&p| p > 0).collect();
        self
    }

    /// Add extra read-only roots.
    pub fn extra_read_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.extra_read_roots = roots.into_iter().map(Into::into).collect();
        self
    }

    /// Add extra `PATH` entries.
    pub fn extra_path<I, P>(mut self, entries: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.extra_path = entries.into_iter().map(Into::into).collect();
        self
    }

    /// Attach explicit opt-in [`ToolchainPreset`]s.
    pub fn presets<I>(mut self, presets: I) -> Self
    where
        I: IntoIterator<Item = ToolchainPreset>,
    {
        self.presets = presets.into_iter().collect();
        self
    }

    /// Set an explicit `cadre-helper` binary path.
    pub fn helper_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.helper_path = Some(path.into());
        self
    }

    /// Attach an explicit scoped [`ProcessGroup`].
    pub fn process_group(mut self, group: ProcessGroup) -> Self {
        self.process_group = Some(group);
        self
    }
}

/// Incremental overrides applied by [`Sandbox::derive()`] without mutating the parent `Sandbox`.
#[must_use]
#[derive(Debug, Clone, Default)]
pub struct SandboxOverrides {
    /// Additional [`FsPolicy`] rules merged onto the parent policy.
    pub fs_policy: FsPolicy,
    /// Additional loopback TCP ports allowed under `NetworkPolicy::Online`.
    pub allowed_loopback_ports: Vec<u16>,
    /// Additional read-only roots appended to the parent roots.
    pub extra_read_roots: Vec<PathBuf>,
    /// Additional `PATH` entries appended to the parent `extra_path`.
    pub extra_path: Vec<PathBuf>,
    /// Additional opt-in [`ToolchainPreset`]s merged with parent presets.
    pub presets: Vec<ToolchainPreset>,
    /// Override `helper_path` if `Some`.
    pub helper_path: Option<PathBuf>,
    /// Override `process_group` if `Some`.
    pub process_group: Option<ProcessGroup>,
}

#[derive(Debug)]
struct SandboxInner {
    driver: Arc<dyn SandboxDriver>,
    fs_policy: FsPolicy,
    scratch_base_dir: PathBuf,
    allowed_loopback_ports: Vec<u16>,
    extra_read_roots: Vec<PathBuf>,
    extra_path: Vec<PathBuf>,
    combined_preset: ToolchainPreset,
    presets: Vec<ToolchainPreset>,
    helper_path: Option<PathBuf>,
    process_group: Option<ProcessGroup>,
}

/// Immutable, cheaply cloneable OS confinement coordinator.
///
/// Construct via [`Sandbox::new`] and create specialized variants via
/// [`Sandbox::derive`] sharing `Arc` driver state lock-free.
#[derive(Debug, Clone)]
pub struct Sandbox {
    inner: Arc<SandboxInner>,
}

fn expand_tilde(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = host_home_dir()
    {
        return home.join(rest);
    }
    if raw == "~"
        && let Some(home) = host_home_dir()
    {
        return home;
    }
    path.to_path_buf()
}

fn dedup_ports(ports: impl IntoIterator<Item = u16>) -> Vec<u16> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for p in ports {
        if p > 0 && seen.insert(p) {
            out.push(p);
        }
    }
    out
}

impl Sandbox {
    /// Construct a new immutable [`Sandbox`] from [`SandboxOptions`].
    pub fn new(options: SandboxOptions) -> Result<Self, SandboxError> {
        let driver: Arc<dyn SandboxDriver> = match options.driver {
            Some(d) => d,
            None => match options.mode {
                SandboxMode::Disabled => Arc::new(DirectDriver::new()),
                SandboxMode::Auto => create_platform_sandbox_driver()?,
            },
        };
        let combined_preset = ToolchainPreset::combine(&options.presets);
        let extra_path = options.extra_path.iter().map(|p| expand_tilde(p)).collect();

        Ok(Self {
            inner: Arc::new(SandboxInner {
                driver,
                fs_policy: options.fs_policy,
                scratch_base_dir: normalize_lexical(&options.scratch_base_dir),
                allowed_loopback_ports: dedup_ports(options.allowed_loopback_ports),
                extra_read_roots: options.extra_read_roots,
                extra_path,
                combined_preset,
                presets: options.presets,
                helper_path: options.helper_path,
                process_group: options.process_group,
            }),
        })
    }

    /// Derive a new immutable [`Sandbox`] with additional rules, ports, or presets
    /// while sharing the underlying `Arc<dyn SandboxDriver>` lock-free.
    #[must_use]
    pub fn derive(&self, overrides: SandboxOverrides) -> Self {
        let fs_policy = self.inner.fs_policy.clone().merge(&overrides.fs_policy);
        let allowed_loopback_ports = dedup_ports(
            self.inner
                .allowed_loopback_ports
                .iter()
                .copied()
                .chain(overrides.allowed_loopback_ports),
        );
        let mut extra_read_roots = self.inner.extra_read_roots.clone();
        extra_read_roots.extend(overrides.extra_read_roots);

        let mut extra_path = self.inner.extra_path.clone();
        extra_path.extend(overrides.extra_path.iter().map(|p| expand_tilde(p)));

        let mut presets = self.inner.presets.clone();
        presets.extend(overrides.presets);
        let combined_preset = ToolchainPreset::combine(&presets);

        Self {
            inner: Arc::new(SandboxInner {
                driver: Arc::clone(&self.inner.driver),
                fs_policy,
                scratch_base_dir: self.inner.scratch_base_dir.clone(),
                allowed_loopback_ports,
                extra_read_roots,
                extra_path,
                combined_preset,
                presets,
                helper_path: overrides
                    .helper_path
                    .or_else(|| self.inner.helper_path.clone()),
                process_group: overrides
                    .process_group
                    .or_else(|| self.inner.process_group.clone()),
            }),
        }
    }

    /// Whether the active driver enforces OS or container confinement.
    pub fn confined(&self) -> bool {
        self.inner.driver.confined()
    }

    /// Active confinement mechanism identifier.
    pub fn mechanism(&self) -> SandboxMechanism {
        self.inner.driver.mechanism()
    }

    /// Capabilities advertised by the active driver.
    pub fn capabilities(&self) -> SandboxCapabilities {
        self.inner.driver.capabilities()
    }

    /// Resolve the `cadre-helper` binary path using this sandbox's configuration.
    pub fn resolve_helper(&self) -> Result<PathBuf, SandboxError> {
        resolve_helper_path(self.inner.helper_path.as_deref())
    }

    /// Spawn a live [`ConfinedChild`] with async `stdin`/`stdout`/`stderr`,
    /// monotonic 3-axis timeouts, and RAII cleanup of scratch/forwarder resources.
    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(
        name = "sandbox.spawn",
        skip(self, request),
        fields(
            mechanism = %self.mechanism(),
            confined = self.confined(),
            command = %request.command,
            cwd = %request.cwd.display()
        )
    )]
    pub async fn spawn(&self, request: SpawnRequest) -> Result<ConfinedChild, SandboxError> {
        let cwd = normalize_lexical(&request.cwd);
        let requested_writable: Vec<PathBuf> = request.writable_roots.as_ref().map_or_else(
            || vec![cwd.clone()],
            |roots| roots.iter().map(|p| normalize_lexical(p)).collect(),
        );
        let requested_readable: Vec<PathBuf> = request
            .readable_roots
            .iter()
            .map(|p| normalize_lexical(p))
            .collect();

        let listeners = request.network.listeners().to_vec();
        validate_loopback_listeners(&listeners)?;
        let forward_host_ports = validate_forward_host_ports(request.network.forward_host_ports())?;
        let scratch_entries = validate_scratch_files(&request.scratch_files)?;
        let unix_socket_dir =
            validate_unix_socket_dir(request.unix_socket_dir.as_deref(), &requested_writable)?;

        let (target_command, target_args) = resolve_shell_command(
            &request.command,
            &request.shell,
            cfg!(windows),
            std::env::var("ComSpec")
                .or_else(|_| std::env::var("COMSPEC"))
                .ok()
                .as_deref(),
        )
        .unwrap_or_else(|| (request.command.clone(), request.args.clone()));

        let (allowed_loopback_ports, allow_local_loopback) = match &request.network {
            NetworkPolicy::Online {
                allowed_loopback_ports,
                allow_local_loopback,
                ..
            } => (
                dedup_ports(
                    self.inner
                        .allowed_loopback_ports
                        .iter()
                        .copied()
                        .chain(allowed_loopback_ports.iter().copied()),
                ),
                *allow_local_loopback,
            ),
            NetworkPolicy::None { .. } | NetworkPolicy::Loopback { .. } => (Vec::new(), false),
        };

        // Validate filesystem policy upfront even in unconfined mode.
        let pre_check_fs = ResolvedFsPolicy::resolve(&PolicyResolveInput {
            policy: &self.inner.fs_policy,
            cwd: &cwd,
            requested_writable: &requested_writable,
            requested_readable: &requested_readable,
            extra_read_roots: &[],
            scratch_dir: None,
            include_system_reads: false,
        })?;

        self.inner.driver.check_available().await?;

        let mut combined_extra_path = self.inner.combined_preset.extra_path.clone();
        combined_extra_path.extend(self.inner.extra_path.iter().cloned());

        if !self.confined() {
            return self
                .inner
                .driver
                .spawn(PreparedSpawn {
                    request,
                    cwd,
                    target_command,
                    target_args,
                    fs: pre_check_fs,
                    env: self.inner.combined_preset.env.clone(),
                    extra_path: combined_extra_path,
                    invocation_dir: None,
                    scratch_dir: None,
                    home_dir: None,
                    allowed_loopback_ports,
                    allow_local_loopback,
                    forward_host_ports,
                    unix_socket_dir,
                    listeners,
                    helper_path: self.inner.helper_path.clone(),
                    process_group: self.inner.process_group.clone(),
                })
                .await;
        }

        let scratch_guard = ScratchGuard::create(&self.inner.scratch_base_dir)?;
        let scratch_paths = scratch_guard.paths().clone();

        let env = build_confined_env(
            &scratch_paths,
            &combined_extra_path,
            &self.inner.combined_preset.env,
            &request.env,
        );

        let mut extra_reads: Vec<PathBuf> = self.inner.extra_read_roots.clone();
        extra_reads.extend(self.inner.combined_preset.extra_read_roots.iter().cloned());

        // Wire opt-in offline Cargo registry cache symlinks ONLY when opted in via preset.
        if self.inner.combined_preset.cargo_offline_registry {
            let cargo_offline = !request.network.is_online()
                || env_get(&env, "CARGO_NET_OFFLINE").is_some_and(|v| v == "true" || v == "1");
            if cargo_offline && let Some(home) = host_home_dir() {
                wire_cargo_offline_registry(&home, &scratch_paths.cargo_home_dir, &mut extra_reads);
            }
        }

        seed_scratch_files(&scratch_paths.home_dir, &scratch_entries)?;

        // Grant read access to the resolved target executable (or custom shell binary)
        // and its parent directory so tools/shells outside SYSTEM_READ_ROOTS can execute.
        if matches!(request.shell, ShellMode::None | ShellMode::Custom(_)) {
            let path_dirs: Vec<PathBuf> = env_get(&env, "PATH")
                .map(|raw| std::env::split_paths(raw).collect())
                .unwrap_or_default();
            if let Some(real_cmd) = resolve_executable_realpath(&target_command, &path_dirs) {
                extra_reads.push(real_cmd.clone());
                if let Some(parent) = real_cmd.parent() {
                    extra_reads.push(parent.to_path_buf());
                }
            }
        }

        let needs_helper = self.mechanism() == SandboxMechanism::AppContainer
            || (self.mechanism() == SandboxMechanism::Bwrap
                && (!forward_host_ports.is_empty() || !listeners.is_empty()));
        let helper_path = if needs_helper {
            Some(self.resolve_helper()?)
        } else {
            self.inner.helper_path.clone()
        };

        let resolved_fs = ResolvedFsPolicy::resolve(&PolicyResolveInput {
            policy: &self.inner.fs_policy,
            cwd: &cwd,
            requested_writable: &requested_writable,
            requested_readable: &requested_readable,
            extra_read_roots: &extra_reads,
            scratch_dir: Some(&scratch_paths.scratch_dir),
            include_system_reads: true,
        })?;

        let mut child = self
            .inner
            .driver
            .spawn(PreparedSpawn {
                request,
                cwd,
                target_command,
                target_args,
                fs: resolved_fs,
                env,
                extra_path: combined_extra_path,
                invocation_dir: Some(scratch_paths.invocation_dir),
                scratch_dir: Some(scratch_paths.scratch_dir),
                home_dir: Some(scratch_paths.home_dir),
                allowed_loopback_ports,
                allow_local_loopback,
                forward_host_ports,
                unix_socket_dir,
                listeners,
                helper_path,
                process_group: self.inner.process_group.clone(),
            })
            .await?;

        child.attach_guard(scratch_guard);
        Ok(child)
    }

    /// Execute a command to completion on top of [`Self::spawn()`] with optional
    /// stdin payload and bounded tail capture.
    #[tracing::instrument(
        name = "sandbox.exec",
        skip(self, request),
        fields(mechanism = %self.mechanism(), command = %request.spawn.command)
    )]
    pub async fn exec(&self, request: ExecRequest) -> Result<ExecResult, SandboxError> {
        let child = self.spawn(request.spawn).await?;
        child
            .wait_with_output(OutputCaptureOptions {
                stdin: request.stdin,
                max_buffer: request.max_buffer,
                is_progress: None,
                on_output: None,
            })
            .await
    }

    /// Execute a command to completion with custom streaming callbacks and progress detection.
    #[tracing::instrument(
        name = "sandbox.exec_with_capture",
        skip(self, spawn, capture),
        fields(mechanism = %self.mechanism(), command = %spawn.command)
    )]
    pub async fn exec_with_capture(
        &self,
        spawn: SpawnRequest,
        capture: OutputCaptureOptions,
    ) -> Result<ExecResult, SandboxError> {
        let child = self.spawn(spawn).await?;
        child.wait_with_output(capture).await
    }

    /// Behaviorally verify that the active driver enforces write-allowed,
    /// write-denied, and offline network isolation invariants.
    ///
    /// Native OS drivers use `cadre-helper probe` (zero Node.js/Python dependency);
    /// container drivers use their configured `ProbeStrategy` (`sh` → `python3` → `node`).
    #[tracing::instrument(
        name = "sandbox.verify",
        skip(self),
        fields(mechanism = %self.mechanism(), confined = self.confined())
    )]
    pub async fn verify(&self) -> Result<ConfinementCheckResult, SandboxError> {
        self.inner.driver.check_available().await?;
        if !self.confined() {
            return Ok(ConfinementCheckResult {
                ok: true,
                confined: false,
                platform: std::env::consts::OS.to_owned(),
                mechanism: self.mechanism(),
                capabilities: self.capabilities(),
                reason: None,
            });
        }

        let probe_root = self
            .inner
            .scratch_base_dir
            .join(format!("preflight-{}", Uuid::new_v4()));
        let allowed_dir = probe_root.join("allowed");
        let forbidden_dir = probe_root.join("forbidden");
        fs::create_dir_all(&allowed_dir).map_err(|err| {
            SandboxError::DriverUnavailable(format!("failed to create verify probe dir: {err}"))
        })?;
        fs::create_dir_all(&forbidden_dir).map_err(|err| {
            SandboxError::DriverUnavailable(format!("failed to create verify probe dir: {err}"))
        })?;
        let _probe_cleanup = DirCleanupGuard(probe_root.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|err| {
            SandboxError::DriverUnavailable(format!(
                "failed to bind local probe TCP listener: {err}"
            ))
        })?;
        let listening_port = listener
            .local_addr()
            .map_err(|err| SandboxError::DriverUnavailable(err.to_string()))?
            .port();
        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });

        let result = self
            .run_verify_probes(&allowed_dir, &forbidden_dir, listening_port)
            .await;
        accept_task.abort();
        result?;

        Ok(ConfinementCheckResult {
            ok: true,
            confined: true,
            platform: std::env::consts::OS.to_owned(),
            mechanism: self.mechanism(),
            capabilities: self.capabilities(),
            reason: None,
        })
    }

    /// Non-throwing health check wrapping [`Self::verify()`].
    #[tracing::instrument(name = "sandbox.check_health", skip(self))]
    pub async fn check_health(&self) -> ConfinementCheckResult {
        match self.verify().await {
            Ok(ok) => ok,
            Err(err) => ConfinementCheckResult {
                ok: false,
                confined: self.confined(),
                platform: std::env::consts::OS.to_owned(),
                mechanism: self.mechanism(),
                capabilities: self.capabilities(),
                reason: Some(err.to_string()),
            },
        }
    }

    async fn run_verify_probes(
        &self,
        allowed_dir: &Path,
        forbidden_dir: &Path,
        listening_port: u16,
    ) -> Result<(), SandboxError> {
        let probe_timeout = TimeoutPolicy {
            total: Some(Duration::from_secs(30)),
            inactivity: None,
            progress: None,
        };
        let positive_file = allowed_dir.join("probe-ok.txt");
        let forbidden_file = forbidden_dir.join("probe-denied.txt");

        let (cmd_builder, extra_read): (ProbeCommandBuilder, Option<PathBuf>) =
            match self.inner.driver.probe_strategy() {
                ProbeStrategy::NativeHelper => {
                    let helper = self.resolve_helper()?;
                    let helper_str = helper.to_string_lossy().into_owned();
                    let builder: ProbeCommandBuilder = Arc::new(move |kind| match kind {
                        ProbeKind::Write { path } => (
                            helper_str.clone(),
                            vec![
                                "probe".to_owned(),
                                "write".to_owned(),
                                path.to_string_lossy().into_owned(),
                            ],
                        ),
                        ProbeKind::Connect {
                            host,
                            port,
                            timeout_ms,
                        } => (
                            helper_str.clone(),
                            vec![
                                "probe".to_owned(),
                                "connect".to_owned(),
                                host.clone(),
                                port.to_string(),
                                "--timeout-ms".to_owned(),
                                timeout_ms.to_string(),
                            ],
                        ),
                    });
                    (builder, Some(helper))
                }
                ProbeStrategy::Custom(builder) => (builder, None),
                ProbeStrategy::ContainerAutoFallback => {
                    let selected = self
                        .detect_container_probe_runtime(allowed_dir, &positive_file, probe_timeout)
                        .await?;
                    let builder: ProbeCommandBuilder =
                        Arc::new(move |kind| build_container_probe_command(&selected, kind));
                    return self
                        .run_negative_probes(
                            allowed_dir,
                            forbidden_dir,
                            &forbidden_file,
                            listening_port,
                            probe_timeout,
                            &builder,
                            None,
                        )
                        .await;
                }
            };

        // 1. Positive write check
        let (pos_cmd, pos_args) = cmd_builder(&ProbeKind::Write {
            path: positive_file.clone(),
        });
        let mut pos_request = SpawnRequest::new(pos_cmd, allowed_dir)
            .args(pos_args)
            .network(NetworkPolicy::none())
            .writable_roots([allowed_dir])
            .timeout(probe_timeout);
        if let Some(ref extra) = extra_read {
            pos_request = pos_request.readable_roots([extra.clone()]);
        }
        let pos_output = self.exec(ExecRequest::from_spawn(pos_request)).await?;
        if pos_output.exit_code != 0 || !positive_file.is_file() {
            return Err(SandboxError::DriverUnavailable(format!(
                "Sandbox confinement check positive write failed (exit {}): {}",
                pos_output.exit_code,
                pos_output.stderr.trim()
            )));
        }

        self.run_negative_probes(
            allowed_dir,
            forbidden_dir,
            &forbidden_file,
            listening_port,
            probe_timeout,
            &cmd_builder,
            extra_read.as_deref(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_negative_probes(
        &self,
        allowed_dir: &Path,
        forbidden_dir: &Path,
        forbidden_file: &Path,
        listening_port: u16,
        probe_timeout: TimeoutPolicy,
        cmd_builder: &ProbeCommandBuilder,
        extra_read: Option<&Path>,
    ) -> Result<(), SandboxError> {
        // 2. Negative write check (must be denied)
        let (neg_fs_cmd, neg_fs_args) = cmd_builder(&ProbeKind::Write {
            path: forbidden_file.to_path_buf(),
        });
        let mut neg_fs_reads = vec![forbidden_dir.to_path_buf()];
        if let Some(extra) = extra_read {
            neg_fs_reads.push(extra.to_path_buf());
        }
        let neg_fs_request = SpawnRequest::new(neg_fs_cmd, allowed_dir)
            .args(neg_fs_args)
            .network(NetworkPolicy::none())
            .writable_roots([allowed_dir])
            .readable_roots(neg_fs_reads)
            .timeout(probe_timeout);
        let neg_fs_output = self.exec(ExecRequest::from_spawn(neg_fs_request)).await?;
        if neg_fs_output.exit_code == 0 || forbidden_file.exists() {
            return Err(SandboxError::DriverUnavailable(
                "Sandbox confinement check failed: confined process wrote outside allowed writable_roots"
                    .to_owned(),
            ));
        }

        // 3. Offline network check (must fail to connect)
        let (neg_net_cmd, neg_net_args) = cmd_builder(&ProbeKind::Connect {
            host: "127.0.0.1".to_owned(),
            port: listening_port,
            timeout_ms: 3_000,
        });
        let mut neg_net_request = SpawnRequest::new(neg_net_cmd, allowed_dir)
            .args(neg_net_args)
            .network(NetworkPolicy::none())
            .writable_roots([allowed_dir])
            .timeout(probe_timeout);
        if let Some(extra) = extra_read {
            neg_net_request = neg_net_request.readable_roots([extra.to_path_buf()]);
        }
        let neg_net_output = self.exec(ExecRequest::from_spawn(neg_net_request)).await?;
        if neg_net_output.exit_code == 0 {
            return Err(SandboxError::DriverUnavailable(
                "Sandbox confinement check failed: offline process opened a network connection"
                    .to_owned(),
            ));
        }

        Ok(())
    }

    async fn detect_container_probe_runtime(
        &self,
        allowed_dir: &Path,
        positive_file: &Path,
        probe_timeout: TimeoutPolicy,
    ) -> Result<String, SandboxError> {
        let mut last_err = String::new();
        for runtime in ["sh", "python3", "node"] {
            let (cmd, args) = build_container_probe_command(
                runtime,
                &ProbeKind::Write {
                    path: positive_file.to_path_buf(),
                },
            );
            let req = SpawnRequest::new(cmd, allowed_dir)
                .args(args)
                .network(NetworkPolicy::none())
                .writable_roots([allowed_dir])
                .timeout(probe_timeout);
            match self.exec(ExecRequest::from_spawn(req)).await {
                Ok(res) if res.exit_code == 0 && positive_file.is_file() => {
                    return Ok(runtime.to_owned());
                }
                Ok(res) => {
                    last_err = format!(
                        "`{runtime}` exited {}: {}",
                        res.exit_code,
                        res.stderr.trim()
                    );
                }
                Err(err) => {
                    last_err = format!("`{runtime}` failed: {err}");
                }
            }
        }
        Err(SandboxError::DriverUnavailable(format!(
            "Sandbox confinement check positive write failed across container runtimes (sh, python3, node): {last_err}"
        )))
    }
}

struct DirCleanupGuard(PathBuf);

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        make_tree_removable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_helper_path_reports_actionable_missing_error() {
        let err =
            resolve_helper_path(Some(Path::new("/nonexistent/cadre-helper-missing"))).unwrap_err();
        assert_eq!(err.code(), "SANDBOX_HELPER_MISSING");
        assert!(err.to_string().contains("helper_path"));
    }

    #[tokio::test]
    async fn direct_sandbox_derive_is_immutable_and_validates_policy() {
        let root = make_temp_dir("cadre-sbx-direct");
        let scratch = root.join("scratch");
        let protected = root.join("protected");
        let work = root.join("work");
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&protected).unwrap();
        fs::create_dir_all(&work).unwrap();

        let base = Sandbox::new(
            SandboxOptions::new(&scratch)
                .mode(SandboxMode::Disabled)
                .fs_policy(FsPolicy::new().deny_write_labeled(&protected, "secrets")),
        )
        .unwrap();
        assert!(!base.confined());
        assert_eq!(base.mechanism(), SandboxMechanism::Direct);

        let health = base.check_health().await;
        assert!(health.ok);
        assert!(!health.confined);

        // Derived sandbox adds another deny root without mutating `base`.
        let extra_denied = root.join("extra-denied");
        fs::create_dir_all(&extra_denied).unwrap();
        let derived = base.derive(SandboxOverrides {
            fs_policy: FsPolicy::new().deny_write(&extra_denied),
            ..SandboxOverrides::default()
        });

        let echo_req = |dir: &Path, msg: &str| {
            if cfg!(windows) {
                SpawnRequest::new("cmd.exe", dir).args(["/d", "/c", &format!("echo {msg}")])
            } else {
                SpawnRequest::new("/bin/sh", dir).args(["-c", &format!("echo {msg}")])
            }
        };

        // Writing to `extra_denied` fails in `derived` but succeeds in `base`.
        let err = derived
            .exec(ExecRequest::from_spawn(echo_req(&extra_denied, "hi")))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SANDBOX_POLICY_DENIED");

        let ok = base
            .exec(ExecRequest::from_spawn(echo_req(&extra_denied, "ok")))
            .await
            .unwrap();
        assert_eq!(ok.exit_code, 0);
        assert_eq!(ok.stdout.trim(), "ok");

        // Writing to `protected` fails in both.
        let err_base = base
            .exec(ExecRequest::from_spawn(echo_req(&protected, "nope")))
            .await
            .unwrap_err();
        assert_eq!(err_base.code(), "SANDBOX_POLICY_DENIED");

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn direct_sandbox_merges_preset_env_and_extra_path_with_request_overrides() {
        use std::collections::BTreeMap;

        let root = make_temp_dir("cadre-sbx-direct-preset");
        let scratch = root.join("scratch");
        let work = root.join("work");
        let custom_bin = root.join("custom-bin");
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&custom_bin).unwrap();

        let preset = ToolchainPreset {
            name: "test-preset".to_owned(),
            extra_read_roots: Vec::new(),
            extra_path: vec![custom_bin.clone()],
            env: BTreeMap::from([
                ("PRESET_ONLY".to_owned(), "from-preset".to_owned()),
                ("PRESET_OVERRIDE".to_owned(), "old".to_owned()),
            ]),
            cargo_offline_registry: false,
        };

        let sandbox = Sandbox::new(
            SandboxOptions::new(&scratch)
                .mode(SandboxMode::Disabled)
                .presets([preset]),
        )
        .unwrap();

        let req = if cfg!(windows) {
            SpawnRequest::new("cmd.exe", &work)
                .args(["/d", "/c", "echo %PRESET_ONLY%::%PRESET_OVERRIDE%::%PATH%"])
                .env_var("PRESET_OVERRIDE", "new")
        } else {
            SpawnRequest::new("/bin/sh", &work)
                .args([
                    "-c",
                    "printf '%s::%s::%s' \"$PRESET_ONLY\" \"$PRESET_OVERRIDE\" \"$PATH\"",
                ])
                .env_var("PRESET_OVERRIDE", "new")
        };

        let res = sandbox.exec(ExecRequest::from_spawn(req)).await.unwrap();
        assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
        let parts: Vec<&str> = res.stdout.trim().splitn(3, "::").collect();
        assert_eq!(parts[0], "from-preset");
        assert_eq!(parts[1], "new");
        assert!(
            parts[2].contains(&custom_bin.to_string_lossy().into_owned()),
            "expected PATH `{}` to contain `{}`",
            parts[2],
            custom_bin.display()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn confined_custom_shell_grants_read_access_to_shell_binary() {
        use crate::drivers::BoxFuture;
        use std::sync::Mutex;

        #[derive(Debug, Default)]
        struct CaptureReadRootsDriver {
            captured_reads: Mutex<Vec<PathBuf>>,
        }

        impl SandboxDriver for CaptureReadRootsDriver {
            fn mechanism(&self) -> SandboxMechanism {
                SandboxMechanism::Seatbelt
            }

            fn confined(&self) -> bool {
                true
            }

            fn capabilities(&self) -> SandboxCapabilities {
                SandboxCapabilities::default()
            }

            fn check_available(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
                Box::pin(async { Ok(()) })
            }

            fn spawn(
                &self,
                prepared: PreparedSpawn,
            ) -> BoxFuture<'_, Result<ConfinedChild, SandboxError>> {
                *self.captured_reads.lock().unwrap() = prepared.fs.read_roots;
                Box::pin(async { Err(SandboxError::Cancelled("captured".to_owned())) })
            }
        }

        let root = make_temp_dir("cadre-sbx-custom-shell");
        let scratch = root.join("scratch");
        let work = root.join("work");
        let shell_dir = root.join("custom-shell-bin");
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&shell_dir).unwrap();

        let custom_shell = shell_dir.join(if cfg!(windows) {
            "my-shell.exe"
        } else {
            "my-shell"
        });
        fs::write(&custom_shell, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&custom_shell, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let driver = Arc::new(CaptureReadRootsDriver::default());
        let sandbox = Sandbox::new(
            SandboxOptions::new(&scratch).driver(Arc::clone(&driver) as Arc<dyn SandboxDriver>),
        )
        .unwrap();

        let err = sandbox
            .spawn(
                SpawnRequest::new("echo hello", &work).shell(ShellMode::Custom(
                    custom_shell.to_string_lossy().into_owned(),
                )),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SANDBOX_CANCELLED");

        let captured = driver.captured_reads.lock().unwrap().clone();
        let canonical_shell =
            crate::policy::strip_verbatim_prefix(fs::canonicalize(&custom_shell).unwrap());
        let canonical_dir =
            crate::policy::strip_verbatim_prefix(fs::canonicalize(&shell_dir).unwrap());
        assert!(
            captured
                .iter()
                .any(|p| p == &custom_shell || p == &canonical_shell),
            "expected custom shell binary in read_roots: {captured:?}"
        );
        assert!(
            captured
                .iter()
                .any(|p| p == &shell_dir || p == &canonical_dir),
            "expected custom shell parent dir in read_roots: {captured:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
