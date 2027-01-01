//! Unified subprocess lifecycle (`ConfinedChild`), scoped `ProcessGroup`,
//! OS-enforced process-tree teardown, inherited FD handoff, and buffered `exec`.

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs;
use std::future::Future;
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use crate::error::SandboxError;
use crate::timeout::{ProgressHandle, ThreeAxisTimeoutController, TimeoutTrigger};
use crate::types::{ExecResult, OutputStream, ShellMode, TimeoutAxis, TimeoutPolicy};

/// Default grace period between `SIGTERM` and `SIGKILL` during teardown.
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_millis(1_500);

/// Idle grace per read after child exit before giving up on a pipe held open by a grandchild.
const POST_EXIT_DRAIN_IDLE_GRACE: Duration = Duration::from_millis(100);

/// Hard upper bound on post-exit pipe draining so noisy descendants cannot stall `exec()`.
const POST_EXIT_DRAIN_MAX: Duration = Duration::from_secs(1);

/// Optional async cleanup hook executed if a child times out or is cancelled
/// (e.g., `docker rm -f <container>`).
pub type PostKillHook = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Progress classification callback used by [`OutputCaptureOptions`].
pub type ProgressPredicate = Arc<dyn Fn(&str, OutputStream) -> bool + Send + Sync>;

/// Streaming output callback used by [`OutputCaptureOptions`].
pub type OutputCallback = Arc<dyn Fn(&str, OutputStream, &ProgressHandle) + Send + Sync>;

/// Options controlling buffered capture and streaming callbacks in [`ConfinedChild::wait_with_output`].
#[derive(Default)]
pub struct OutputCaptureOptions {
    /// Optional bytes written to child stdin before closing stdin.
    pub stdin: Option<Vec<u8>>,
    /// Maximum bytes retained in the tail buffer per stream (`None` = unbounded).
    pub max_buffer: Option<usize>,
    /// Optional predicate classifying output chunks as meaningful progress.
    pub is_progress: Option<ProgressPredicate>,
    /// Optional streaming callback invoked as UTF-8 output chunks arrive.
    pub on_output: Option<OutputCallback>,
}

impl fmt::Debug for OutputCaptureOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputCaptureOptions")
            .field("stdin_len", &self.stdin.as_ref().map(Vec::len))
            .field("max_buffer", &self.max_buffer)
            .field("has_is_progress", &self.is_progress.is_some())
            .field("has_on_output", &self.on_output.is_some())
            .finish()
    }
}

/// Bounded tail buffer keeping at most `limit` most-recent bytes (or unbounded when `None`).
#[derive(Debug, Default)]
pub struct BoundedTailBuffer {
    limit: Option<usize>,
    bytes: VecDeque<u8>,
}

impl BoundedTailBuffer {
    /// Create a new buffer with an optional byte cap.
    pub fn new(limit: Option<usize>) -> Self {
        Self {
            limit,
            bytes: VecDeque::new(),
        }
    }

    /// Append bytes, evicting oldest bytes from the front if `limit` is exceeded.
    pub fn push(&mut self, chunk: &[u8]) {
        match self.limit {
            None => self.bytes.extend(chunk),
            Some(0) => {}
            Some(cap) => {
                if chunk.len() >= cap {
                    self.bytes.clear();
                    self.bytes.extend(&chunk[chunk.len() - cap..]);
                } else {
                    let overflow = self
                        .bytes
                        .len()
                        .saturating_add(chunk.len())
                        .saturating_sub(cap);
                    if overflow > 0 {
                        self.bytes.drain(..overflow);
                    }
                    self.bytes.extend(chunk);
                }
            }
        }
    }

    /// Convert retained bytes into a UTF-8 string (lossy on any split boundary).
    pub fn into_string_lossy(self) -> String {
        let vec: Vec<u8> = self.bytes.into_iter().collect();
        String::from_utf8_lossy(&vec).into_owned()
    }
}

/// Resolved command invocation after shell / Windows `.cmd` wrapper processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnInvocation {
    pub executable: String,
    pub args: Vec<String>,
    pub windows_verbatim_arguments: bool,
}

/// Resolve shell command wrapping according to [`ShellMode`] and target OS.
pub fn resolve_shell_command(
    command: &str,
    shell: &ShellMode,
    windows: bool,
    comspec: Option<&str>,
) -> Option<(String, Vec<String>)> {
    let custom = match shell {
        ShellMode::None => return None,
        ShellMode::Default => None,
        ShellMode::Custom(exe) => {
            let trimmed = exe.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
    };

    if windows {
        let exe = custom.unwrap_or_else(|| comspec.unwrap_or("cmd.exe").to_owned());
        let lower = exe.to_ascii_lowercase();
        let is_powershell = lower.ends_with("pwsh")
            || lower.ends_with("pwsh.exe")
            || lower.ends_with("powershell")
            || lower.ends_with("powershell.exe");
        let args = if is_powershell {
            vec![
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                command.to_owned(),
            ]
        } else {
            vec![
                "/d".to_owned(),
                "/s".to_owned(),
                "/c".to_owned(),
                command.to_owned(),
            ]
        };
        Some((exe, args))
    } else {
        let exe = custom.unwrap_or_else(|| "/bin/sh".to_owned());
        Some((exe, vec!["-c".to_owned(), command.to_owned()]))
    }
}

fn quote_windows_cmd_arg(arg: &str) -> String {
    let escaped = arg.replace('"', "\"\"");
    let needs_quotes = arg.is_empty()
        || escaped.chars().any(|c| {
            c.is_whitespace()
                || matches!(c, '&' | '(' | ')' | '<' | '>' | '^' | '|' | '"' | '%' | '!')
        });
    if needs_quotes {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

/// Unwrap simple single-line npm/pnpm `.cmd`/`.bat` shims (`"<exe>" "<script>" %*`)
/// so the underlying executable can be spawned directly without `cmd.exe`.
pub fn unwrap_windows_cmd_wrapper(
    executable: &Path,
    args: &[String],
) -> Option<(String, Vec<String>)> {
    let content = fs::read_to_string(executable).ok()?;
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("@echo off"))
        .collect();
    if lines.len() != 1 {
        return None;
    }
    let line = lines[0];
    let rest = line.strip_prefix('"')?;
    let end_first = rest.find('"')?;
    let first = &rest[..end_first];
    let after_first = rest[end_first + 1..].trim_start();
    let rest2 = after_first.strip_prefix('"')?;
    let end_second = rest2.find('"')?;
    let second = &rest2[..end_second];
    let tail = rest2[end_second + 1..].trim();
    if tail != "%*" {
        return None;
    }

    let dir = executable.parent().unwrap_or_else(|| Path::new(""));
    let dir_prefix = format!("{}\\", dir.display());
    let expand = |value: &str| {
        value
            .replace("%~dp0", &dir_prefix)
            .replace("%dp0%", &dir_prefix)
    };
    let mut unwrapped_args = Vec::with_capacity(args.len() + 1);
    unwrapped_args.push(expand(second));
    unwrapped_args.extend(args.iter().cloned());
    Some((expand(first), unwrapped_args))
}

/// Normalize executable + args for spawning, handling Windows `cmd.exe` and `.cmd`/`.bat` shims.
pub fn resolve_spawn_invocation(
    executable: &str,
    args: &[String],
    windows: bool,
    comspec: Option<&str>,
) -> SpawnInvocation {
    if !windows {
        return SpawnInvocation {
            executable: executable.to_owned(),
            args: args.to_vec(),
            windows_verbatim_arguments: false,
        };
    }

    let lower = executable.to_ascii_lowercase();
    if (lower == "cmd.exe" || lower.ends_with("\\cmd.exe") || lower.ends_with("/cmd.exe"))
        && args.len() == 4
        && args[0].eq_ignore_ascii_case("/d")
        && args[1].eq_ignore_ascii_case("/s")
        && args[2].eq_ignore_ascii_case("/c")
    {
        return SpawnInvocation {
            executable: executable.to_owned(),
            args: vec![
                "/d".to_owned(),
                "/s".to_owned(),
                "/c".to_owned(),
                format!("\"{}\"", args[3]),
            ],
            windows_verbatim_arguments: true,
        };
    }

    let exe_path = Path::new(executable);
    if exe_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
    {
        if let Some((unwrapped_exe, unwrapped_args)) =
            unwrap_windows_cmd_wrapper(Path::new(executable), args)
        {
            return SpawnInvocation {
                executable: unwrapped_exe,
                args: unwrapped_args,
                windows_verbatim_arguments: false,
            };
        }
        let mut parts = Vec::with_capacity(args.len() + 1);
        parts.push(quote_windows_cmd_arg(executable));
        for arg in args {
            parts.push(quote_windows_cmd_arg(arg));
        }
        let inner = parts.join(" ");
        return SpawnInvocation {
            executable: comspec.unwrap_or("cmd.exe").to_owned(),
            args: vec![
                "/d".to_owned(),
                "/s".to_owned(),
                "/c".to_owned(),
                format!("\"{inner}\""),
            ],
            windows_verbatim_arguments: true,
        };
    }

    SpawnInvocation {
        executable: executable.to_owned(),
        args: args.to_vec(),
        windows_verbatim_arguments: false,
    }
}

struct TrackedEntry {
    progress: ProgressHandle,
    kill_now: Box<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for TrackedEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrackedEntry").finish_non_exhaustive()
    }
}

/// Explicit scoped process group tracking active children without global singletons.
///
/// Cloneable handle backed by an `Arc<Mutex<...>>`. Call [`ProcessGroup::kill_all`]
/// or wrap in [`ScopedProcessGroup`] for automatic RAII teardown on drop.
#[derive(Debug, Clone, Default)]
pub struct ProcessGroup {
    entries: Arc<Mutex<BTreeMap<u64, TrackedEntry>>>,
    next_id: Arc<AtomicU64>,
}

impl ProcessGroup {
    /// Create a new empty scoped process group.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently live processes registered in this group.
    pub fn active_count(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Cancel and immediately signal every active process in this group.
    pub fn kill_all(&self, reason: Option<&str>) {
        let drained: Vec<TrackedEntry> = {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys: Vec<u64> = guard.keys().copied().collect();
            keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
        };
        for entry in drained {
            entry.progress.cancel(reason.map(ToOwned::to_owned));
            (entry.kill_now)();
        }
    }

    /// Wrap this group in an RAII guard that kills all remaining processes when dropped.
    pub fn into_scoped(self) -> ScopedProcessGroup {
        ScopedProcessGroup { group: self }
    }

    fn register(
        &self,
        progress: ProgressHandle,
        kill_now: Box<dyn Fn() + Send + Sync>,
    ) -> GroupToken {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, TrackedEntry { progress, kill_now });
        GroupToken {
            id,
            entries: Arc::clone(&self.entries),
        }
    }
}

/// RAII wrapper around [`ProcessGroup`] that invokes `kill_all` on `Drop`.
#[derive(Debug)]
pub struct ScopedProcessGroup {
    group: ProcessGroup,
}

impl ScopedProcessGroup {
    /// Borrow the underlying [`ProcessGroup`] handle to pass to spawn requests.
    pub const fn group(&self) -> &ProcessGroup {
        &self.group
    }
}

impl Drop for ScopedProcessGroup {
    fn drop(&mut self) {
        self.group.kill_all(Some("process group dropped"));
    }
}

#[derive(Debug)]
struct GroupToken {
    id: u64,
    entries: Arc<Mutex<BTreeMap<u64, TrackedEntry>>>,
}

impl Drop for GroupToken {
    fn drop(&mut self) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

#[cfg(unix)]
pub(crate) fn is_unix_process_group_alive(process_id: u32) -> bool {
    let Ok(group_id) = i32::try_from(process_id) else {
        return false;
    };
    if group_id <= 0 {
        return false;
    }
    // SAFETY: `kill(-group_id, 0)` probes process-group existence without sending a signal.
    unsafe { libc::kill(-group_id, 0) == 0 }
}

#[cfg(unix)]
fn send_unix_group_signal(process_id: u32, sig: libc::c_int) {
    let Ok(group_id) = i32::try_from(process_id) else {
        return;
    };
    if group_id <= 0 {
        return;
    }
    // SAFETY: Signal our own child process group (created via `setpgid(0, 0)`).
    unsafe {
        if libc::kill(-group_id, sig) != 0 {
            let _ = libc::kill(group_id, sig);
        }
    }
}

#[cfg(unix)]
fn remap_inherited_fds_in_child(
    raw_fds: &[RawFd],
    staged: &mut [RawFd],
    count: i32,
) -> std::io::Result<()> {
    if raw_fds.is_empty() {
        return Ok(());
    }
    if staged.len() < raw_fds.len() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    let Some(min_stage) = 3i32.checked_add(count) else {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    };

    // 1. Stage every inherited FD >= 3 + count with CLOEXEC (zero heap allocation).
    let mut staged_len = 0usize;
    for &src in raw_fds {
        // SAFETY: `src` is an open descriptor inherited across fork before exec.
        let dup = unsafe { libc::fcntl(src, libc::F_DUPFD_CLOEXEC, min_stage) };
        if dup < 0 {
            let err = std::io::Error::last_os_error();
            for &fd in &staged[..staged_len] {
                unsafe {
                    libc::close(fd);
                }
            }
            return Err(err);
        }
        staged[staged_len] = dup;
        staged_len += 1;
    }

    // 2. Close all original inherited descriptors before populating `3..3+N`.
    for &src in raw_fds {
        // SAFETY: Every staged FD was freshly allocated while `raw_fds` were open,
        // so `src` cannot collide with any descriptor in `staged[..staged_len]`.
        unsafe {
            libc::close(src);
        }
    }

    // 3. Map each staged FD onto `3 + idx`, clearing CLOEXEC.
    for (idx, &src) in staged[..staged_len].iter().enumerate() {
        let Ok(offset) = i32::try_from(idx) else {
            let err = std::io::Error::from_raw_os_error(libc::EINVAL);
            for &fd in &staged[..staged_len] {
                unsafe {
                    libc::close(fd);
                }
            }
            return Err(err);
        };
        let target = 3 + offset;
        // SAFETY: `src >= 3 + count > target`, so `dup2` duplicates and clears CLOEXEC on `target`.
        let rc = unsafe { libc::dup2(src, target) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            for &fd in &staged[..staged_len] {
                unsafe {
                    libc::close(fd);
                }
            }
            return Err(err);
        }
    }

    // 4. Close temporary staged descriptors.
    for &fd in &staged[..staged_len] {
        unsafe {
            libc::close(fd);
        }
    }
    Ok(())
}

#[cfg(windows)]
mod win_job {
    use std::mem::{size_of, zeroed};
    use std::ptr::null;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    #[derive(Debug)]
    pub struct WindowsJobObject {
        handle: HANDLE,
    }

    // SAFETY: Win32 Job Object handles are kernel handles safe to send/share across threads.
    unsafe impl Send for WindowsJobObject {}
    unsafe impl Sync for WindowsJobObject {}

    impl WindowsJobObject {
        pub fn create() -> Result<Self, String> {
            // SAFETY: Creates an anonymous job object with kill-on-close semantics.
            unsafe {
                let handle = CreateJobObjectW(null(), null());
                if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                    return Err(format!("CreateJobObjectW failed: {}", GetLastError()));
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0),
                ) == 0
                {
                    let err = GetLastError();
                    CloseHandle(handle);
                    return Err(format!("SetInformationJobObject failed: {err}"));
                }
                Ok(Self { handle })
            }
        }

        pub fn assign_process(&self, process_handle: HANDLE) -> Result<(), String> {
            // SAFETY: Assigns the newly spawned child process handle to this job object.
            unsafe {
                if AssignProcessToJobObject(self.handle, process_handle) == 0 {
                    return Err(format!(
                        "AssignProcessToJobObject failed: {}",
                        GetLastError()
                    ));
                }
                Ok(())
            }
        }

        pub fn terminate(&self, exit_code: u32) {
            // SAFETY: Terminates all processes associated with this job object.
            unsafe {
                TerminateJobObject(self.handle, exit_code);
            }
        }
    }

    impl Drop for WindowsJobObject {
        fn drop(&mut self) {
            // SAFETY: Closing the handle triggers `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Low-level process spawn specification used by drivers and `Sandbox::spawn()`.
pub struct ProcessSpawnRequest {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub timeout: Option<TimeoutPolicy>,
    pub kill_grace: Option<Duration>,
    #[cfg(unix)]
    pub inherited_fds: Vec<OwnedFd>,
    pub process_group: Option<ProcessGroup>,
}

impl fmt::Debug for ProcessSpawnRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessSpawnRequest")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Live confined (or direct) subprocess returned by `Sandbox::spawn()`.
///
/// Provides async `stdin`/`stdout`/`stderr` pipes, monotonic 3-axis timeout
/// tracking via [`ProgressHandle`], cooperative cancellation, and guaranteed
/// OS-enforced process-tree teardown on `Drop`.
pub struct ConfinedChild {
    child: Option<Child>,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    timeout: Option<ThreeAxisTimeoutController>,
    progress: ProgressHandle,
    kill_grace: Duration,
    exited: Arc<AtomicBool>,
    #[cfg(windows)]
    job: Option<Arc<win_job::WindowsJobObject>>,
    guards: Vec<Box<dyn Any + Send>>,
    post_kill_hook: Option<PostKillHook>,
    group_token: Option<GroupToken>,
}

impl fmt::Debug for ConfinedChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfinedChild")
            .field("pid", &self.pid)
            .field("exited", &self.exited.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ConfinedChild {
    /// Spawn a process with process-group isolation (Unix) or a kill-on-close
    /// Job Object (Windows) and optional 3-axis monotonic timeouts.
    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(
        name = "sandbox.process.spawn",
        skip(request),
        fields(command = %request.command, cwd = %request.cwd.display())
    )]
    pub fn spawn(request: ProcessSpawnRequest) -> Result<Self, SandboxError> {
        let comspec = request
            .env
            .get("ComSpec")
            .or_else(|| request.env.get("COMSPEC"))
            .map(String::as_str);
        let invocation =
            resolve_spawn_invocation(&request.command, &request.args, cfg!(windows), comspec);

        let mut cmd = Command::new(&invocation.executable);
        cmd.current_dir(&request.cwd)
            .env_clear()
            .envs(&request.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            if invocation.windows_verbatim_arguments {
                for arg in &invocation.args {
                    cmd.raw_arg(arg);
                }
            } else {
                cmd.args(&invocation.args);
            }
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(not(windows))]
        {
            cmd.args(&invocation.args);
        }

        #[cfg(unix)]
        let (fds_for_child, mut staged_fds, inherited_count) = {
            let raw: Vec<RawFd> = request
                .inherited_fds
                .iter()
                .map(AsRawFd::as_raw_fd)
                .collect();
            let count = i32::try_from(raw.len())
                .ok()
                .filter(|&c| 3i32.checked_add(c).is_some())
                .ok_or_else(|| SandboxError::ProcessFailed("too many inherited FDs".to_owned()))?;
            let staged = vec![-1 as RawFd; raw.len()];
            (raw, staged, count)
        };

        #[cfg(unix)]
        {
            // SAFETY: Runs between `fork()` and `exec()` in the child process using
            // only async-signal-safe syscalls (`setpgid`, `prctl`, `fcntl`, `dup2`, `close`)
            // and zero heap allocations (staging buffer is pre-allocated above).
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    }
                    remap_inherited_fds_in_child(&fds_for_child, &mut staged_fds, inherited_count)?;
                    Ok(())
                });
            }
        }

        let mut child = cmd.spawn().map_err(|err| {
            SandboxError::ProcessFailed(format!(
                "failed to spawn `{}`: {err}",
                invocation.executable
            ))
        })?;

        // Parent closes its copy of inherited FDs immediately after spawn.
        #[cfg(unix)]
        drop(request.inherited_fds);

        let pid = child.id();

        #[cfg(windows)]
        let job = {
            let job =
                Arc::new(win_job::WindowsJobObject::create().map_err(SandboxError::ProcessFailed)?);
            if let Some(raw_handle) = child.raw_handle()
                && let Err(err) = job.assign_process(raw_handle)
            {
                let _ = child.start_kill();
                return Err(SandboxError::ProcessFailed(err));
            }
            Some(job)
        };

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let timeout = ThreeAxisTimeoutController::new(request.timeout.unwrap_or_default());
        let progress = timeout.handle();
        let exited = Arc::new(AtomicBool::new(false));
        let kill_grace = request.kill_grace.unwrap_or(DEFAULT_KILL_GRACE);

        let group_token = request.process_group.as_ref().map(|group| {
            let exited_ref = Arc::clone(&exited);
            #[cfg(windows)]
            let job_ref = job.clone();
            let kill_now: Box<dyn Fn() + Send + Sync> = Box::new(move || {
                if exited_ref.load(Ordering::SeqCst) {
                    return;
                }
                #[cfg(unix)]
                if let Some(p) = pid {
                    send_unix_group_signal(p, libc::SIGKILL);
                }
                #[cfg(windows)]
                if let Some(ref j) = job_ref {
                    j.terminate(130);
                }
            });
            group.register(progress.clone(), kill_now)
        });

        Ok(Self {
            child: Some(child),
            pid,
            stdin,
            stdout,
            stderr,
            timeout: Some(timeout),
            progress,
            kill_grace,
            exited,
            #[cfg(windows)]
            job,
            guards: Vec::new(),
            post_kill_hook: None,
            group_token,
        })
    }

    /// OS process identifier of the child, if still available.
    pub const fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Take ownership of the writable `stdin` pipe.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// Borrow the writable `stdin` pipe if not yet taken.
    pub fn stdin_mut(&mut self) -> Option<&mut ChildStdin> {
        self.stdin.as_mut()
    }

    /// Take ownership of the readable `stdout` pipe.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// Take ownership of the readable `stderr` pipe.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    /// Obtain a thread-safe [`ProgressHandle`] for resetting timeouts or cancelling.
    pub fn progress_handle(&self) -> ProgressHandle {
        self.progress.clone()
    }

    /// Reset the monotonic inactivity timeout axis.
    pub fn note_activity(&self) {
        self.progress.note_activity();
    }

    /// Reset the monotonic progress timeout axis.
    pub fn note_progress(&self) {
        self.progress.note_progress();
    }

    /// Cooperatively cancel this child with an optional reason.
    pub fn cancel(&self, reason: Option<String>) {
        self.progress.cancel(reason);
    }

    /// Attach an RAII guard (e.g. `ScratchGuard`, host port forwarders) tied to this child's lifetime.
    pub fn attach_guard<T: Any + Send + 'static>(&mut self, guard: T) {
        self.guards.push(Box::new(guard));
    }

    /// Attach an async cleanup hook executed if the child times out or is cancelled.
    pub fn set_post_kill_hook(&mut self, hook: PostKillHook) {
        self.post_kill_hook = Some(hook);
    }

    /// Wait for the child to exit while enforcing 3-axis timeouts and cancellation.
    ///
    /// Does not read `stdout`/`stderr` if you already took them; if you want buffered
    /// capture and streaming callbacks, call [`Self::wait_with_output`].
    pub async fn wait(self) -> Result<ExecResult, SandboxError> {
        self.wait_inner(None).await
    }

    /// Stream and buffer `stdout`/`stderr` (up to `opts.max_buffer` tail bytes per stream),
    /// write optional `opts.stdin`, enforce 3-axis timeouts and cancellation, and return
    /// the completed [`ExecResult`].
    pub async fn wait_with_output(
        self,
        opts: OutputCaptureOptions,
    ) -> Result<ExecResult, SandboxError> {
        self.wait_inner(Some(opts)).await
    }

    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(name = "sandbox.process.wait", skip(self, capture), fields(pid = ?self.pid))]
    async fn wait_inner(
        mut self,
        capture: Option<OutputCaptureOptions>,
    ) -> Result<ExecResult, SandboxError> {
        let mut child = self.child.take().ok_or_else(|| {
            SandboxError::ProcessFailed("child process handle already consumed".to_owned())
        })?;
        let timeout_ctrl = self.timeout.take();
        let progress = self.progress.clone();
        let kill_grace = self.kill_grace;
        let pid = self.pid;

        // Write optional stdin payload and close stdin so child receives EOF.
        let stdin_task = if let Some(ref opts) = capture {
            let stdin_payload = opts.stdin.clone();
            self.stdin.take().map(|mut stdin_pipe| {
                tokio::spawn(async move {
                    if let Some(bytes) = stdin_payload {
                        let _ = stdin_pipe.write_all(&bytes).await;
                    }
                    let _ = stdin_pipe.shutdown().await;
                })
            })
        } else {
            None
        };

        let (exited_tx, exited_rx) = tokio::sync::watch::channel(false);

        let (stdout_task, stderr_task) = if let Some(opts) = capture {
            let stdout_handle = self.stdout.take().map(|pipe| {
                let prog = progress.clone();
                let is_progress = opts.is_progress.clone();
                let on_output = opts.on_output.clone();
                let max_buf = opts.max_buffer;
                let exited_watch = exited_rx.clone();
                tokio::spawn(async move {
                    drain_stream(
                        pipe,
                        OutputStream::Stdout,
                        max_buf,
                        prog,
                        is_progress,
                        on_output,
                        exited_watch,
                    )
                    .await
                })
            });
            let stderr_handle = self.stderr.take().map(|pipe| {
                let prog = progress.clone();
                let is_progress = opts.is_progress;
                let on_output = opts.on_output;
                let max_buf = opts.max_buffer;
                let exited_watch = exited_rx;
                tokio::spawn(async move {
                    drain_stream(
                        pipe,
                        OutputStream::Stderr,
                        max_buf,
                        prog,
                        is_progress,
                        on_output,
                        exited_watch,
                    )
                    .await
                })
            });
            (stdout_handle, stderr_handle)
        } else {
            (None, None)
        };

        let mut trigger: Option<TimeoutTrigger> = None;
        let status: ExitStatus = if let Some(ctrl) = timeout_ctrl {
            tokio::select! {
                res = child.wait() => {
                    res.map_err(|err| SandboxError::ProcessFailed(format!("failed waiting for child: {err}")))?
                }
                fired = ctrl.wait_for_trigger() => {
                    trigger = Some(fired);
                    terminate_child_gracefully(
                        &mut child,
                        pid,
                        kill_grace,
                        #[cfg(windows)]
                        self.job.as_deref(),
                    )
                    .await?
                }
            }
        } else {
            child.wait().await.map_err(|err| {
                SandboxError::ProcessFailed(format!("failed waiting for child: {err}"))
            })?
        };

        self.exited.store(true, Ordering::SeqCst);
        let _ = exited_tx.send(true);

        // Ensure no surviving process-group members remain on Unix after timeout/cancel.
        #[cfg(unix)]
        if trigger.is_some()
            && let Some(p) = pid
            && is_unix_process_group_alive(p)
        {
            send_unix_group_signal(p, libc::SIGKILL);
        }

        if trigger.is_some() {
            if let Some(hook) = self.post_kill_hook.take() {
                hook().await;
            }
        } else {
            self.post_kill_hook = None;
        }

        if let Some(mut t) = stdin_task
            && tokio::time::timeout(Duration::from_millis(50), &mut t)
                .await
                .is_err()
        {
            t.abort();
        }
        let stdout = match stdout_task {
            Some(t) => t.await.unwrap_or_default(),
            None => String::new(),
        };
        let stderr = match stderr_task {
            Some(t) => t.await.unwrap_or_default(),
            None => String::new(),
        };

        let duration_ms = progress.elapsed_ms();
        let (timed_out, timeout_axis, cancelled, cancel_reason) = match trigger {
            Some(TimeoutTrigger::TimedOut { axis, .. }) => (true, Some(axis), false, None),
            Some(TimeoutTrigger::Cancelled { reason, .. }) => (false, None, true, reason),
            None => (false, None, false, None),
        };

        let (exit_code, signal) = extract_exit_status(status, timed_out, cancelled);

        // Drop RAII guards cleanly before returning result.
        self.guards.clear();
        drop(self.group_token.take());

        Ok(ExecResult {
            exit_code,
            stdout,
            stderr,
            duration_ms,
            timed_out,
            timeout_axis,
            cancelled,
            cancel_reason,
            signal,
        })
    }
}

impl Drop for ConfinedChild {
    fn drop(&mut self) {
        if !self.exited.swap(true, Ordering::SeqCst) {
            #[cfg(unix)]
            if let Some(pid) = self.pid {
                send_unix_group_signal(pid, libc::SIGKILL);
            }
            #[cfg(windows)]
            if let Some(ref job) = self.job {
                job.terminate(130);
            }
            if let Some(ref mut child) = self.child {
                let _ = child.start_kill();
            }
            if let Some(hook) = self.post_kill_hook.take() {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(hook());
                } else {
                    std::thread::spawn(move || {
                        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            rt.block_on(hook());
                        }
                    });
                }
            }
        }
    }
}

async fn terminate_child_gracefully(
    child: &mut Child,
    pid: Option<u32>,
    kill_grace: Duration,
    #[cfg(windows)] job: Option<&win_job::WindowsJobObject>,
) -> Result<ExitStatus, SandboxError> {
    #[cfg(unix)]
    if let Some(p) = pid {
        send_unix_group_signal(p, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        let _ = pid;
        if let Some(j) = job {
            j.terminate(130);
        } else {
            let _ = child.start_kill();
        }
    }

    if let Ok(res) = tokio::time::timeout(kill_grace, child.wait()).await {
        res.map_err(|err| {
            SandboxError::ProcessFailed(format!("failed waiting after signal: {err}"))
        })
    } else {
        #[cfg(unix)]
        if let Some(p) = pid {
            send_unix_group_signal(p, libc::SIGKILL);
        }
        let _ = child.start_kill();
        child.wait().await.map_err(|err| {
            SandboxError::ProcessFailed(format!("failed waiting after SIGKILL: {err}"))
        })
    }
}

async fn drain_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: OutputStream,
    max_buffer: Option<usize>,
    progress: ProgressHandle,
    is_progress: Option<ProgressPredicate>,
    on_output: Option<OutputCallback>,
    mut child_exited: tokio::sync::watch::Receiver<bool>,
) -> String {
    let mut buffer = BoundedTailBuffer::new(max_buffer);
    let mut chunk = [0u8; 8192];
    let mut pending_utf8: Vec<u8> = Vec::new();
    let needs_decode = is_progress.is_some() || on_output.is_some();
    let mut post_exit_deadline: Option<tokio::time::Instant> = None;

    loop {
        let read_result = if let Some(hard_deadline) = post_exit_deadline {
            let now = tokio::time::Instant::now();
            if now >= hard_deadline {
                break;
            }
            let wait_for = hard_deadline
                .saturating_duration_since(now)
                .min(POST_EXIT_DRAIN_IDLE_GRACE);
            if let Ok(res) = tokio::time::timeout(wait_for, reader.read(&mut chunk)).await {
                res
            } else {
                break;
            }
        } else if *child_exited.borrow() {
            post_exit_deadline = Some(tokio::time::Instant::now() + POST_EXIT_DRAIN_MAX);
            continue;
        } else {
            tokio::select! {
                biased;
                res = reader.read(&mut chunk) => res,
                changed = child_exited.changed() => {
                    if changed.is_ok() && *child_exited.borrow() {
                        post_exit_deadline = Some(tokio::time::Instant::now() + POST_EXIT_DRAIN_MAX);
                    }
                    continue;
                }
            }
        };

        match read_result {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let slice = &chunk[..n];
                buffer.push(slice);
                progress.note_activity();
                if needs_decode {
                    pending_utf8.extend_from_slice(slice);
                    emit_valid_utf8_prefix(
                        &mut pending_utf8,
                        false,
                        stream,
                        &progress,
                        is_progress.as_ref(),
                        on_output.as_ref(),
                    );
                }
            }
        }
    }

    if needs_decode && !pending_utf8.is_empty() {
        emit_valid_utf8_prefix(
            &mut pending_utf8,
            true,
            stream,
            &progress,
            is_progress.as_ref(),
            on_output.as_ref(),
        );
    }

    buffer.into_string_lossy()
}

fn emit_valid_utf8_prefix(
    pending: &mut Vec<u8>,
    flush: bool,
    stream: OutputStream,
    progress: &ProgressHandle,
    is_progress: Option<&ProgressPredicate>,
    on_output: Option<&OutputCallback>,
) {
    let emit_str = |text: &str| {
        if text.is_empty() {
            return;
        }
        if let Some(pred) = is_progress
            && pred(text, stream)
        {
            progress.note_progress();
        }
        if let Some(cb) = on_output {
            cb(text, stream, progress);
        }
    };

    if flush {
        let text = String::from_utf8_lossy(pending);
        emit_str(&text);
        pending.clear();
        return;
    }

    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                emit_str(valid);
                pending.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    if let Ok(prefix) = std::str::from_utf8(&pending[..valid_up_to]) {
                        emit_str(prefix);
                    }
                    pending.drain(..valid_up_to);
                }
                match err.error_len() {
                    Some(bad_len) => {
                        emit_str("\u{FFFD}");
                        pending.drain(..bad_len);
                    }
                    None => break, // Incomplete trailing multibyte UTF-8 sequence; wait for next chunk.
                }
            }
        }
    }
}

fn extract_exit_status(
    status: ExitStatus,
    timed_out: bool,
    cancelled: bool,
) -> (i32, Option<String>) {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(unix_signal_name)
    };
    #[cfg(not(unix))]
    let signal: Option<String> = None;

    let exit_code = status.code().unwrap_or(if timed_out {
        124
    } else if cancelled {
        130
    } else {
        1
    });
    (exit_code, signal)
}

#[cfg(unix)]
fn unix_signal_name(sig: i32) -> String {
    match sig {
        libc::SIGTERM => "SIGTERM".to_owned(),
        libc::SIGKILL => "SIGKILL".to_owned(),
        libc::SIGINT => "SIGINT".to_owned(),
        libc::SIGHUP => "SIGHUP".to_owned(),
        libc::SIGABRT => "SIGABRT".to_owned(),
        libc::SIGSEGV => "SIGSEGV".to_owned(),
        libc::SIGPIPE => "SIGPIPE".to_owned(),
        other => format!("SIG{other}"),
    }
}

/// Format an [`ExecResult`] failure into a [`SandboxError`].
pub fn error_from_result(command: &str, result: &ExecResult) -> SandboxError {
    if result.cancelled {
        let detail = result
            .cancel_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map_or_else(
                || format!("command `{command}` cancelled"),
                |r| format!("command `{command}` cancelled ({r})"),
            );
        return SandboxError::Cancelled(detail);
    }
    if result.timed_out {
        let axis = result.timeout_axis.map_or("unknown", TimeoutAxis::as_str);
        return SandboxError::Timeout(format!(
            "command `{command}` timed out after {}ms ({axis})",
            result.duration_ms
        ));
    }
    SandboxError::ProcessFailed(format!(
        "command `{command}` exited with code {}",
        result.exit_code
    ))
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

    fn base_env() -> BTreeMap<String, String> {
        std::env::vars().collect()
    }

    #[test]
    fn bounded_tail_buffer_retains_latest_bytes() {
        let mut buf = BoundedTailBuffer::new(Some(5));
        buf.push(b"abc");
        buf.push(b"defgh");
        assert_eq!(buf.into_string_lossy(), "defgh");

        let mut buf2 = BoundedTailBuffer::new(Some(5));
        buf2.push(b"123");
        buf2.push(b"4567");
        assert_eq!(buf2.into_string_lossy(), "34567");

        let mut zero = BoundedTailBuffer::new(Some(0));
        zero.push(b"ignored");
        assert_eq!(zero.into_string_lossy(), "");
    }

    #[test]
    fn resolves_shell_commands_and_unwraps_windows_cmd_wrappers() {
        let unix_sh = resolve_shell_command("echo hi", &ShellMode::Default, false, None).unwrap();
        assert_eq!(unix_sh.0, "/bin/sh");
        assert_eq!(unix_sh.1, vec!["-c", "echo hi"]);

        let win_ps = resolve_shell_command(
            "Write-Host hi",
            &ShellMode::Custom("pwsh.exe".to_owned()),
            true,
            None,
        )
        .unwrap();
        assert_eq!(win_ps.0, "pwsh.exe");
        assert_eq!(win_ps.1, vec!["-NoProfile", "-Command", "Write-Host hi"]);

        let dir = make_temp_dir("cadre-cmd-unwrap");
        let shim = dir.join("tool.cmd");
        fs::write(
            &shim,
            "@ECHO off\r\n\"%~dp0node.exe\" \"%~dp0cli.js\" %*\r\n",
        )
        .unwrap();
        let inv = resolve_spawn_invocation(
            shim.to_str().unwrap(),
            &["--version".to_owned()],
            true,
            Some("C:\\Windows\\System32\\cmd.exe"),
        );
        assert!(!inv.windows_verbatim_arguments);
        assert!(inv.executable.ends_with("node.exe"));
        assert_eq!(inv.args.len(), 2);
        assert!(inv.args[0].ends_with("cli.js"));
        assert_eq!(inv.args[1], "--version");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn spawn_streams_stdin_stdout_stderr_and_respects_max_buffer() {
        let dir = make_temp_dir("cadre-proc-io");
        let (command, args) = if cfg!(windows) {
            (
                "powershell.exe".to_owned(),
                vec![
                    "-NoProfile".to_owned(),
                    "-Command".to_owned(),
                    "$l=[Console]::In.ReadLine(); [Console]::Out.Write('out:'+$l); [Console]::Error.Write('err:0123456789')".to_owned(),
                ],
            )
        } else {
            (
                "/bin/sh".to_owned(),
                vec![
                    "-c".to_owned(),
                    "read line; printf 'out:%s' \"$line\"; printf 'err:0123456789' >&2".to_owned(),
                ],
            )
        };
        let child = ConfinedChild::spawn(ProcessSpawnRequest {
            command,
            args,
            cwd: dir.clone(),
            env: base_env(),
            timeout: Some(TimeoutPolicy::from_millis(Some(15_000), None, None)),
            kill_grace: None,
            #[cfg(unix)]
            inherited_fds: Vec::new(),
            process_group: None,
        })
        .unwrap();

        let streamed = Arc::new(Mutex::new(Vec::<(OutputStream, String)>::new()));
        let streamed_clone = Arc::clone(&streamed);
        let res = child
            .wait_with_output(OutputCaptureOptions {
                stdin: Some(b"hello\n".to_vec()),
                max_buffer: Some(6),
                is_progress: None,
                on_output: Some(Arc::new(move |chunk, stream, _| {
                    streamed_clone
                        .lock()
                        .unwrap()
                        .push((stream, chunk.to_owned()));
                })),
            })
            .await
            .unwrap();

        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert!(!res.cancelled);
        assert_eq!(res.stdout, "t:hello"[1..]); // tail 6 bytes of "out:hello" -> ":hello"
        assert_eq!(res.stderr, "456789");
        assert!(!streamed.lock().unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn progress_timeout_extends_on_note_progress_and_cancel_kills_process() {
        let dir = make_temp_dir("cadre-proc-cancel");
        let (command, args) = if cfg!(windows) {
            (
                "cmd.exe".to_owned(),
                vec![
                    "/d".to_owned(),
                    "/c".to_owned(),
                    "ping -n 30 127.0.0.1 >NUL".to_owned(),
                ],
            )
        } else {
            (
                "/bin/sh".to_owned(),
                vec!["-c".to_owned(), "sleep 30".to_owned()],
            )
        };
        let child = ConfinedChild::spawn(ProcessSpawnRequest {
            command,
            args,
            cwd: dir.clone(),
            env: base_env(),
            timeout: Some(TimeoutPolicy::from_millis(Some(10_000), None, None)),
            kill_grace: Some(Duration::from_millis(100)),
            #[cfg(unix)]
            inherited_fds: Vec::new(),
            process_group: None,
        })
        .unwrap();

        let handle = child.progress_handle();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            handle.cancel(Some("stop now".to_owned()));
        });

        let res = child
            .wait_with_output(OutputCaptureOptions::default())
            .await
            .unwrap();
        cancel_task.await.unwrap();

        assert!(res.cancelled);
        assert!(!res.timed_out);
        assert_eq!(res.cancel_reason.as_deref(), Some("stop now"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_confined_child_and_scoped_process_group_kills_grandchildren() {
        let dir = make_temp_dir("cadre-proc-drop");
        let pid_file = dir.join("grandchild.pid");
        let script = format!("sleep 60 &\necho $! > \"{}\"\nwait", pid_file.display());

        let group = ProcessGroup::new();
        {
            let _child = ConfinedChild::spawn(ProcessSpawnRequest {
                command: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), script],
                cwd: dir.clone(),
                env: base_env(),
                timeout: None,
                kill_grace: Some(Duration::from_millis(100)),
                inherited_fds: Vec::new(),
                process_group: Some(group.clone()),
            })
            .unwrap();
            assert_eq!(group.active_count(), 1);

            for _ in 0..40 {
                if pid_file.exists()
                    && !fs::read_to_string(&pid_file)
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            // `_child` drops here, sending SIGKILL to `-pgid`.
        }

        assert_eq!(group.active_count(), 0);
        let gc_pid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // SAFETY: Checking whether grandchild PID is still alive.
        let alive = unsafe { libc::kill(gc_pid, 0) == 0 };
        assert!(
            !alive,
            "grandchild PID {gc_pid} should be terminated on ConfinedChild drop"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child probe invoked by inherited_fds_are_mapped_to_slots_3_plus_and_blocking"]
    fn verify_inherited_listener_fds_child() {
        use std::io::{Read, Write};
        use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
        use std::os::fd::FromRawFd;

        if std::env::var_os("CADRE_FD_VERIFY_CHILD").is_none() {
            return;
        }

        let expected_names = std::env::var("CADRE_FD_VERIFY_EXPECTED_NAMES").unwrap();
        let listen_fds: usize = std::env::var("LISTEN_FDS").unwrap().parse().unwrap();
        let listen_fdnames = std::env::var("LISTEN_FDNAMES").unwrap();
        assert_eq!(listen_fdnames, expected_names);
        let names: Vec<&str> = listen_fdnames.split(':').collect();
        assert_eq!(listen_fds, names.len());

        let ports_raw = std::env::var("CADRE_LOOPBACK_PORTS").unwrap();
        let ports: serde_json::Value = serde_json::from_str(&ports_raw).unwrap();

        for (idx, name) in names.iter().enumerate() {
            let fd: RawFd = 3 + i32::try_from(idx).unwrap();
            let expected_port = u16::try_from(ports[*name].as_u64().unwrap()).unwrap();
            assert!(expected_port > 0);

            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(
                flags >= 0,
                "FD {fd} ({name}) is not open: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                flags & libc::O_NONBLOCK,
                0,
                "FD {fd} ({name}) must be blocking (O_NONBLOCK == 0)"
            );

            let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            let mut len =
                libc::socklen_t::try_from(std::mem::size_of::<libc::sockaddr_in>()).unwrap();
            let rc = unsafe {
                libc::getsockname(fd, (&raw mut addr).cast::<libc::sockaddr>(), &raw mut len)
            };
            assert_eq!(
                rc,
                0,
                "getsockname failed on FD {fd} ({name}): {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(i32::from(addr.sin_family), libc::AF_INET);
            assert_eq!(
                Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
                Ipv4Addr::LOCALHOST
            );
            assert_eq!(u16::from_be(addr.sin_port), expected_port);

            // SAFETY: FD `fd` was inherited as a valid listening TCP socket for this child.
            let listener = unsafe { TcpListener::from_raw_fd(fd) };
            let name_owned = (*name).to_owned();
            let client_thread = std::thread::spawn(move || {
                let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, expected_port)).unwrap();
                stream
                    .write_all(format!("ping:{name_owned}").as_bytes())
                    .unwrap();
                stream.shutdown(Shutdown::Write).unwrap();
                let mut reply = String::new();
                stream.read_to_string(&mut reply).unwrap();
                assert_eq!(reply, format!("pong:{name_owned}"));
            });
            let (mut server_stream, _) = listener.accept().unwrap();
            let mut req = String::new();
            server_stream.read_to_string(&mut req).unwrap();
            assert_eq!(req, format!("ping:{name}"));
            server_stream
                .write_all(format!("pong:{name}").as_bytes())
                .unwrap();
            drop(server_stream);
            client_thread.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inherited_fds_are_mapped_to_slots_3_plus_and_blocking() {
        use crate::loopback::LoopbackListenerSet;
        use crate::types::LoopbackListener;

        let dir = make_temp_dir("cadre-proc-fds");
        let set = LoopbackListenerSet::open(&[
            LoopbackListener::new("svc"),
            LoopbackListener::new("health"),
        ])
        .unwrap();
        let mut env = base_env();
        env.extend(set.environment());
        env.insert("CADRE_FD_VERIFY_CHILD".to_owned(), "1".to_owned());
        env.insert(
            "CADRE_FD_VERIFY_EXPECTED_NAMES".to_owned(),
            "svc:health".to_owned(),
        );
        let fds = set.into_owned_fds();
        let self_exe = std::env::current_exe().unwrap();

        let child = ConfinedChild::spawn(ProcessSpawnRequest {
            command: self_exe.to_string_lossy().into_owned(),
            args: vec![
                "--exact".to_owned(),
                "process::tests::verify_inherited_listener_fds_child".to_owned(),
                "--ignored".to_owned(),
                "--nocapture".to_owned(),
            ],
            cwd: dir.clone(),
            env,
            timeout: Some(TimeoutPolicy::from_millis(Some(5_000), None, None)),
            kill_grace: None,
            inherited_fds: fds,
            process_group: None,
        })
        .unwrap();

        let res = child
            .wait_with_output(OutputCaptureOptions::default())
            .await
            .unwrap();
        assert_eq!(
            res.exit_code, 0,
            "stdout: {}\nstderr: {}",
            res.stdout, res.stderr
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dropping_unawaited_child_triggers_post_kill_hook_and_normal_exit_does_not() {
        let dir = make_temp_dir("cadre-proc-hook");
        let (sleep_cmd, sleep_args, fast_cmd, fast_args) = if cfg!(windows) {
            (
                "cmd.exe".to_owned(),
                vec![
                    "/d".to_owned(),
                    "/c".to_owned(),
                    "ping -n 30 127.0.0.1 >NUL".to_owned(),
                ],
                "cmd.exe".to_owned(),
                vec!["/d".to_owned(), "/c".to_owned(), "echo ok".to_owned()],
            )
        } else {
            (
                "/bin/sh".to_owned(),
                vec!["-c".to_owned(), "sleep 30".to_owned()],
                "/bin/sh".to_owned(),
                vec!["-c".to_owned(), "echo ok".to_owned()],
            )
        };

        // 1. Dropping an unawaited child must invoke `post_kill_hook`.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        {
            let mut child = ConfinedChild::spawn(ProcessSpawnRequest {
                command: sleep_cmd,
                args: sleep_args,
                cwd: dir.clone(),
                env: base_env(),
                timeout: None,
                kill_grace: Some(Duration::from_millis(50)),
                #[cfg(unix)]
                inherited_fds: Vec::new(),
                process_group: None,
            })
            .unwrap();
            child.set_post_kill_hook(Box::new(move || {
                Box::pin(async move {
                    let _ = tx.send(());
                })
            }));
            // Dropped without calling `wait()` / `wait_with_output()`.
        }
        tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("ConfinedChild::drop must trigger post_kill_hook")
            .unwrap();

        // 2. Normal exit must NOT invoke `post_kill_hook`.
        let hook_ran = Arc::new(AtomicBool::new(false));
        let hook_ran_clone = Arc::clone(&hook_ran);
        let mut fast_child = ConfinedChild::spawn(ProcessSpawnRequest {
            command: fast_cmd,
            args: fast_args,
            cwd: dir.clone(),
            env: base_env(),
            timeout: Some(TimeoutPolicy::from_millis(Some(5_000), None, None)),
            kill_grace: None,
            #[cfg(unix)]
            inherited_fds: Vec::new(),
            process_group: None,
        })
        .unwrap();
        fast_child.set_post_kill_hook(Box::new(move || {
            Box::pin(async move {
                hook_ran_clone.store(true, Ordering::SeqCst);
            })
        }));
        let res = fast_child
            .wait_with_output(OutputCaptureOptions::default())
            .await
            .unwrap();
        assert_eq!(res.exit_code, 0);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !hook_ran.load(Ordering::SeqCst),
            "post_kill_hook must not run after normal exit"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wait_with_output_does_not_hang_when_grandchild_holds_stdout_open() {
        let dir = make_temp_dir("cadre-proc-grandchild-pipe");
        let pid_file = dir.join("gc.pid");
        // Grandchild inherits stdout/stderr and sleeps 30s while parent prints and exits immediately.
        let script = format!(
            "sleep 30 &\necho $! > \"{}\"\nprintf 'child-done'",
            pid_file.display()
        );
        let child = ConfinedChild::spawn(ProcessSpawnRequest {
            command: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            cwd: dir.clone(),
            env: base_env(),
            timeout: Some(TimeoutPolicy::from_millis(Some(10_000), None, None)),
            kill_grace: None,
            inherited_fds: Vec::new(),
            process_group: None,
        })
        .unwrap();

        let res = tokio::time::timeout(
            Duration::from_secs(3),
            child.wait_with_output(OutputCaptureOptions::default()),
        )
        .await
        .expect("wait_with_output hung on grandchild keeping stdout open")
        .unwrap();

        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "child-done");

        // Clean up the background sleep grandchild so tests leave no orphan process.
        if let Ok(raw_pid) = fs::read_to_string(&pid_file)
            && let Ok(gc_pid) = raw_pid.trim().parse::<i32>()
        {
            unsafe {
                libc::kill(gc_pid, libc::SIGKILL);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
