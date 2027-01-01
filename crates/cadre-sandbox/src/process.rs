use std::fmt;
use std::io;
use std::pin::Pin;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::error::{Result, SandboxError};
use crate::scratch::InvocationScratch;
use crate::timeout::ThreeAxisTimeout;
use crate::types::{ExecOutput, TimeoutAxis, TimeoutPolicy};

/// Teardown callback executed when a `ConfinedChild` exits, is cancelled, times out,
/// or is dropped (e.g., `docker rm -f` or Windows `AppContainer` profile/ACE cleanup).
pub trait TeardownHook: Send + Sync + fmt::Debug {
    fn teardown(&self);
}

/// Async `stdin` handle for a `ConfinedChild`.
#[derive(Debug)]
pub struct ChildStdin {
    inner: ChildStdinInner,
}

#[derive(Debug)]
enum ChildStdinInner {
    Tokio(tokio::process::ChildStdin),
    #[cfg(windows)]
    Pipe(win_pipe::WinAsyncWriter),
}

impl ChildStdin {
    pub(crate) fn from_tokio(inner: tokio::process::ChildStdin) -> Self {
        Self {
            inner: ChildStdinInner::Tokio(inner),
        }
    }

    #[cfg(windows)]
    pub(crate) fn from_raw_file(file: std::fs::File) -> Self {
        Self {
            inner: ChildStdinInner::Pipe(win_pipe::WinAsyncWriter::new(file)),
        }
    }
}

impl AsyncWrite for ChildStdin {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().inner {
            ChildStdinInner::Tokio(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            ChildStdinInner::Pipe(p) => Pin::new(p).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            ChildStdinInner::Tokio(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            ChildStdinInner::Pipe(p) => Pin::new(p).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            ChildStdinInner::Tokio(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            ChildStdinInner::Pipe(p) => Pin::new(p).poll_shutdown(cx),
        }
    }
}

/// Async `stdout` handle for a `ConfinedChild`.
#[derive(Debug)]
pub struct ChildStdout {
    inner: ChildStdoutInner,
}

#[derive(Debug)]
enum ChildStdoutInner {
    Tokio(tokio::process::ChildStdout),
    #[cfg(windows)]
    Pipe(win_pipe::WinAsyncReader),
}

impl ChildStdout {
    pub(crate) fn from_tokio(inner: tokio::process::ChildStdout) -> Self {
        Self {
            inner: ChildStdoutInner::Tokio(inner),
        }
    }

    #[cfg(windows)]
    pub(crate) fn from_raw_file(file: std::fs::File) -> Self {
        Self {
            inner: ChildStdoutInner::Pipe(win_pipe::WinAsyncReader::new(file)),
        }
    }
}

impl AsyncRead for ChildStdout {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            ChildStdoutInner::Tokio(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            ChildStdoutInner::Pipe(p) => Pin::new(p).poll_read(cx, buf),
        }
    }
}

/// Async `stderr` handle for a `ConfinedChild`.
#[derive(Debug)]
pub struct ChildStderr {
    inner: ChildStderrInner,
}

#[derive(Debug)]
enum ChildStderrInner {
    Tokio(tokio::process::ChildStderr),
    #[cfg(windows)]
    Pipe(win_pipe::WinAsyncReader),
}

impl ChildStderr {
    pub(crate) fn from_tokio(inner: tokio::process::ChildStderr) -> Self {
        Self {
            inner: ChildStderrInner::Tokio(inner),
        }
    }

    #[cfg(windows)]
    pub(crate) fn from_raw_file(file: std::fs::File) -> Self {
        Self {
            inner: ChildStderrInner::Pipe(win_pipe::WinAsyncReader::new(file)),
        }
    }
}

impl AsyncRead for ChildStderr {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            ChildStderrInner::Tokio(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            ChildStderrInner::Pipe(p) => Pin::new(p).poll_read(cx, buf),
        }
    }
}

/// Exit status normalized across Tokio and raw Win32 process backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildExitStatus {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

impl ChildExitStatus {
    pub fn success(self) -> bool {
        self.exit_code == Some(0) && self.signal.is_none()
    }

    fn from_std(status: ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;

        Self {
            exit_code: status.code(),
            signal,
        }
    }
}

pub(crate) enum ChildBackend {
    Tokio {
        child: tokio::process::Child,
        #[cfg(windows)]
        job: Option<win_job::WinJobObject>,
    },
    #[cfg(windows)]
    Win32 {
        process: win_job::Win32Process,
        job: win_job::WinJobObject,
    },
}

impl fmt::Debug for ChildBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tokio { child, .. } => f
                .debug_struct("Tokio")
                .field("pid", &child.id())
                .finish_non_exhaustive(),
            #[cfg(windows)]
            Self::Win32 { process, .. } => f
                .debug_struct("Win32")
                .field("pid", &process.pid())
                .finish_non_exhaustive(),
        }
    }
}

/// A live confined child process owning its OS process group / Windows Job Object,
/// invocation scratch directory, teardown hook, cancellation token, and timeout tracker.
#[derive(Debug)]
pub struct ConfinedChild {
    backend: ChildBackend,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    scratch: Option<InvocationScratch>,
    teardown: Option<Box<dyn TeardownHook>>,
    cancel: CancellationToken,
    timeout: Arc<ThreeAxisTimeout>,
    timeout_policy: TimeoutPolicy,
    started_at: Instant,
    terminated: bool,
}

impl ConfinedChild {
    /// Spawns a configured `tokio::process::Command` in an isolated process group /
    /// Windows Job Object with piped `stdout`/`stderr` (and optional piped `stdin`),
    /// returning a managed `ConfinedChild`.
    pub(crate) fn spawn_tokio_command(
        cmd: &mut Command,
        pipe_stdin: bool,
        scratch: InvocationScratch,
        teardown: Option<Box<dyn TeardownHook>>,
        cancel: CancellationToken,
        timeout_policy: TimeoutPolicy,
    ) -> Result<Self> {
        cmd.stdin(if pipe_stdin {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        });
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.kill_on_drop(true);
        configure_process_group(cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| SandboxError::spawn_failed(format!("failed to spawn process: {e}")))?;

        let pid = child.id();

        #[cfg(windows)]
        let job = {
            let job = win_job::WinJobObject::create()?;
            if let Some(raw_handle) = child.raw_handle() {
                job.assign_raw_handle(raw_handle)?;
            }
            Some(job)
        };

        let stdin = child.stdin.take().map(ChildStdin::from_tokio);
        let stdout = child.stdout.take().map(ChildStdout::from_tokio);
        let stderr = child.stderr.take().map(ChildStderr::from_tokio);

        Ok(Self {
            backend: ChildBackend::Tokio {
                child,
                #[cfg(windows)]
                job,
            },
            pid,
            stdin,
            stdout,
            stderr,
            scratch: Some(scratch),
            teardown,
            cancel,
            timeout: ThreeAxisTimeout::new(timeout_policy),
            timeout_policy,
            started_at: Instant::now(),
            terminated: false,
        })
    }

    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_win32_process(
        process: win_job::Win32Process,
        job: win_job::WinJobObject,
        stdin: Option<ChildStdin>,
        stdout: Option<ChildStdout>,
        stderr: Option<ChildStderr>,
        scratch: InvocationScratch,
        teardown: Option<Box<dyn TeardownHook>>,
        cancel: CancellationToken,
        timeout_policy: TimeoutPolicy,
    ) -> Self {
        let pid = Some(process.pid());
        Self {
            backend: ChildBackend::Win32 { process, job },
            pid,
            stdin,
            stdout,
            stderr,
            scratch: Some(scratch),
            teardown,
            cancel,
            timeout: ThreeAxisTimeout::new(timeout_policy),
            timeout_policy,
            started_at: Instant::now(),
            terminated: false,
        }
    }

    /// Returns the OS process ID of the direct child (or sandbox wrapper), if available.
    pub const fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Returns a clone of the child's cancellation token.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Triggers cancellation for this child.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Records semantic progress, resetting the `progress_ms` timeout axis.
    pub fn note_progress(&self) {
        self.timeout.note_progress();
    }

    /// Records stream activity, resetting the `inactivity_ms` timeout axis.
    pub fn note_activity(&self) {
        self.timeout.note_activity();
    }

    /// Returns a shared handle to the child's three-axis timeout tracker.
    pub fn timeout_tracker(&self) -> Arc<ThreeAxisTimeout> {
        Arc::clone(&self.timeout)
    }

    /// Takes ownership of the piped `stdin` handle.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// Takes ownership of the piped `stdout` handle.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// Takes ownership of the piped `stderr` handle.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    /// Immediately terminates the entire OS process tree (process group / Job Object)
    /// and invokes any attached teardown hook.
    pub async fn kill(&mut self) -> Result<()> {
        let grace = Duration::from_millis(self.timeout_policy.kill_grace_ms);
        self.terminate_tree(grace).await;
        self.run_teardown();
        Ok(())
    }

    /// Waits for the child to exit while honoring cancellation and three-axis timeouts.
    ///
    /// Runs teardown hooks and removes the scratch directory once the process finishes.
    pub async fn wait(mut self) -> Result<ChildExitStatus> {
        let grace = Duration::from_millis(self.timeout_policy.kill_grace_ms);
        let cancel = self.cancel.clone();
        let timeout = Arc::clone(&self.timeout);

        let status = tokio::select! {
            res = self.wait_backend() => {
                self.terminated = true;
                res?
            }
            () = cancel.cancelled() => {
                self.terminate_tree(grace).await;
                self.run_teardown();
                self.scratch.take();
                return Err(SandboxError::cancelled("confined child was cancelled"));
            }
            axis = timeout.wait_expired() => {
                self.terminate_tree(grace).await;
                self.run_teardown();
                self.scratch.take();
                return Err(SandboxError::timeout(format!(
                    "confined child exceeded {axis:?} timeout"
                )));
            }
        };

        self.run_teardown();
        self.scratch.take();
        Ok(status)
    }

    /// Collects `stdout` and `stderr` up to `max_output_bytes` per stream while racing
    /// against cancellation and three-axis timeouts, with a bounded post-exit pipe drain
    /// so detached grandchildren cannot hang collection.
    pub async fn wait_with_output(
        mut self,
        stdin_payload: Option<String>,
        max_output_bytes: usize,
    ) -> Result<ExecOutput> {
        // Feed optional stdin payload concurrently so large inputs never deadlock against stdout.
        let stdin_task = if let Some(mut stdin) = self.stdin.take() {
            if let Some(payload) = stdin_payload {
                Some(tokio::spawn(async move {
                    let _ = stdin.write_all(payload.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                }))
            } else {
                drop(stdin);
                None
            }
        } else {
            None
        };

        let stdout_buf = Arc::new(Mutex::new(DrainBuffer::new(max_output_bytes)));
        let stderr_buf = Arc::new(Mutex::new(DrainBuffer::new(max_output_bytes)));

        let stdout_task = self.stdout.take().map(|stream| {
            spawn_drain_task(stream, Arc::clone(&stdout_buf), Arc::clone(&self.timeout))
        });
        let stderr_task = self.stderr.take().map(|stream| {
            spawn_drain_task(stream, Arc::clone(&stderr_buf), Arc::clone(&self.timeout))
        });

        let grace = Duration::from_millis(self.timeout_policy.kill_grace_ms);
        let drain_limit = Duration::from_millis(self.timeout_policy.post_exit_drain_ms);
        let cancel = self.cancel.clone();
        let timeout = Arc::clone(&self.timeout);

        let mut exit_code = None;
        let mut signal = None;
        let mut timed_out: Option<TimeoutAxis> = None;
        let mut cancelled = false;

        tokio::select! {
            res = self.wait_backend() => {
                self.terminated = true;
                let status = res?;
                exit_code = status.exit_code;
                signal = status.signal;
            }
            () = cancel.cancelled() => {
                cancelled = true;
                self.terminate_tree(grace).await;
            }
            axis = timeout.wait_expired() => {
                timed_out = Some(axis);
                self.terminate_tree(grace).await;
            }
        }

        if let Some(handle) = stdin_task {
            handle.abort();
        }

        // Bounded post-exit pipe drain: if a detached grandchild inherited stdout/stderr,
        // wait at most `post_exit_drain_ms`, then hard-kill the tree and abort drain tasks.
        let mut drain_timed_out = false;
        if let Some(handle) = stdout_task
            && tokio::time::timeout(drain_limit, handle).await.is_err()
        {
            drain_timed_out = true;
        }
        if let Some(handle) = stderr_task {
            let remaining = if drain_timed_out {
                Duration::ZERO
            } else {
                drain_limit
            };
            if tokio::time::timeout(remaining, handle).await.is_err() {
                drain_timed_out = true;
            }
        }

        if drain_timed_out {
            // Kill any detached grandchildren still holding pipes open.
            self.force_kill_tree_now();
        }

        self.run_teardown();
        self.scratch.take();

        let (stdout_bytes, stdout_truncated) = extract_drain_buffer(&stdout_buf);
        let (stderr_bytes, stderr_truncated) = extract_drain_buffer(&stderr_buf);
        let duration_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(ExecOutput {
            exit_code,
            signal,
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            stdout_truncated,
            stderr_truncated,
            timed_out,
            cancelled,
            duration_ms,
        })
    }

    async fn wait_backend(&mut self) -> Result<ChildExitStatus> {
        match &mut self.backend {
            ChildBackend::Tokio { child, .. } => {
                let status = child
                    .wait()
                    .await
                    .map_err(|e| SandboxError::io("failed while waiting for confined child", &e))?;
                Ok(ChildExitStatus::from_std(status))
            }
            #[cfg(windows)]
            ChildBackend::Win32 { process, .. } => process.wait().await,
        }
    }

    async fn terminate_tree(&mut self, grace: Duration) {
        if self.terminated {
            self.force_kill_tree_now();
            return;
        }

        #[cfg(unix)]
        {
            if let Some(pid) = self.pid {
                kill_unix_group(pid, libc::SIGTERM);
            }
            let ChildBackend::Tokio { child, .. } = &mut self.backend;
            if tokio::time::timeout(grace, child.wait()).await.is_err() {
                if let Some(pid) = self.pid {
                    kill_unix_group(pid, libc::SIGKILL);
                }
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            } else if let Some(pid) = self.pid {
                // Direct child exited cleanly; ensure no stray process-group descendants linger.
                kill_unix_group(pid, libc::SIGKILL);
            }
            self.terminated = true;
        }

        #[cfg(windows)]
        {
            let _ = grace;
            self.force_kill_tree_now();
            match &mut self.backend {
                ChildBackend::Tokio { child, .. } => {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                }
                ChildBackend::Win32 { process, .. } => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), process.wait()).await;
                }
            }
            self.terminated = true;
        }
    }

    fn force_kill_tree_now(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            kill_unix_group(pid, libc::SIGKILL);
        }

        #[cfg(windows)]
        match &mut self.backend {
            ChildBackend::Tokio { job, child } => {
                if let Some(j) = job {
                    j.terminate();
                }
                let _ = child.start_kill();
            }
            ChildBackend::Win32 { job, .. } => {
                job.terminate();
            }
        }
    }

    fn run_teardown(&mut self) {
        if let Some(hook) = self.teardown.take() {
            hook.teardown();
        }
    }
}

impl Drop for ConfinedChild {
    fn drop(&mut self) {
        if !self.terminated {
            self.force_kill_tree_now();
            self.terminated = true;
        }
        self.run_teardown();
        if let Some(scratch) = self.scratch.take() {
            drop(scratch);
        }
    }
}

#[derive(Debug)]
struct DrainBuffer {
    bytes: Vec<u8>,
    max_bytes: usize,
    truncated: bool,
}

impl DrainBuffer {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max_bytes,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.bytes.len() < self.max_bytes {
            let remaining = self.max_bytes - self.bytes.len();
            if chunk.len() <= remaining {
                self.bytes.extend_from_slice(chunk);
            } else {
                self.bytes.extend_from_slice(&chunk[..remaining]);
                self.truncated = true;
            }
        } else if !chunk.is_empty() {
            self.truncated = true;
        }
    }
}

fn spawn_drain_task<R>(
    mut stream: R,
    buf: Arc<Mutex<DrainBuffer>>,
    timeout: Arc<ThreeAxisTimeout>,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    timeout.note_activity();
                    if let Ok(mut guard) = buf.lock() {
                        guard.push(&chunk[..n]);
                    }
                }
                Err(err) => {
                    warn!(error = %err, "error draining confined child pipe");
                    break;
                }
            }
        }
    })
}

fn extract_drain_buffer(buf: &Arc<Mutex<DrainBuffer>>) -> (Vec<u8>, bool) {
    match buf.lock() {
        Ok(mut guard) => (std::mem::take(&mut guard.bytes), guard.truncated),
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            (std::mem::take(&mut guard.bytes), guard.truncated)
        }
    }
}

/// Configures a `tokio::process::Command` to spawn as the leader of a new Unix process
/// group (`setpgid(0, 0)`) so the entire descendant tree can be signalled atomically.
#[cfg(unix)]
pub(crate) fn configure_process_group(cmd: &mut Command) {
    // SAFETY: `libc::setpgid(0, 0)` is async-signal-safe and places the newly forked child
    // into its own process group before `exec`.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn configure_process_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn kill_unix_group(pid: u32, sig: i32) {
    let Ok(group_id) = libc::pid_t::try_from(pid) else {
        return;
    };
    if group_id <= 0 {
        return;
    }
    // SAFETY: `kill(-group_id, sig)` signals every process in the child's process group.
    let rc = unsafe { libc::kill(-group_id, sig) };
    if rc != 0 {
        // Fallback to signalling the direct PID if process group already dissolved.
        // SAFETY: `group_id` is positive.
        let _ = unsafe { libc::kill(group_id, sig) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::remove_tree_force;
    use uuid::Uuid;

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_post_exit_drain_does_not_hang_on_detached_grandchild() {
        let base = std::env::temp_dir().join(format!("cadre-proc-test-{}", Uuid::new_v4()));
        let scratch = InvocationScratch::create(&base, &[]).unwrap();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("echo hi; (sleep 30) &");

        let policy = TimeoutPolicy {
            post_exit_drain_ms: 120,
            ..TimeoutPolicy::default()
        };

        let start = Instant::now();
        let child = ConfinedChild::spawn_tokio_command(
            &mut cmd,
            false,
            scratch,
            None,
            CancellationToken::new(),
            policy,
        )
        .unwrap();

        let output = child.wait_with_output(None, 4096).await.unwrap();
        let elapsed = start.elapsed();

        assert_eq!(output.exit_code, Some(0));
        assert!(output.stdout.contains("hi"));
        assert!(
            elapsed < Duration::from_secs(3),
            "post-exit pipe drain hung: elapsed={elapsed:?}"
        );

        let _ = remove_tree_force(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_truncates_cleanly_at_max_output_bytes() {
        let base = std::env::temp_dir().join(format!("cadre-trunc-test-{}", Uuid::new_v4()));
        let scratch = InvocationScratch::create(&base, &[]).unwrap();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("dd if=/dev/zero bs=1024 count=32 2>/dev/null | tr '\\0' 'A'");

        let child = ConfinedChild::spawn_tokio_command(
            &mut cmd,
            false,
            scratch,
            None,
            CancellationToken::new(),
            TimeoutPolicy::default(),
        )
        .unwrap();

        let output = child.wait_with_output(None, 1024).await.unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert!(output.stdout_truncated);
        assert_eq!(output.stdout.len(), 1024);

        let _ = remove_tree_force(&base);
    }
}

#[cfg(windows)]
pub(crate) mod win_job {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };

    use crate::error::{Result, SandboxError};
    use crate::process::ChildExitStatus;

    /// RAII wrapper around a Win32 Job Object configured with `KILL_ON_JOB_CLOSE`.
    #[derive(Debug)]
    pub(crate) struct WinJobObject {
        handle: HANDLE,
    }

    // SAFETY: Win32 job object handles are safe to send and share across threads.
    unsafe impl Send for WinJobObject {}
    unsafe impl Sync for WinJobObject {}

    impl WinJobObject {
        pub(crate) fn create() -> Result<Self> {
            // SAFETY: Passing null security attributes and null name creates an anonymous Job Object.
            let handle = unsafe { CreateJobObjectW(null_mut(), null_mut()) };
            if handle.is_null() {
                return Err(SandboxError::io(
                    "CreateJobObjectW failed",
                    &std::io::Error::last_os_error(),
                ));
            }

            // SAFETY: Zero-initialized Win32 POD struct.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            // SAFETY: `handle` is valid and `info` has exact size for `JobObjectExtendedLimitInformation`.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast::<c_void>(),
                    u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                        .unwrap_or(u32::MAX),
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                // SAFETY: Closing freshly created handle on error.
                unsafe {
                    CloseHandle(handle);
                }
                return Err(SandboxError::io("SetInformationJobObject failed", &err));
            }

            Ok(Self { handle })
        }

        pub(crate) fn assign_raw_handle(&self, process_handle: *mut c_void) -> Result<()> {
            // SAFETY: Both `self.handle` and `process_handle` are live Win32 handles.
            let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
            if ok == 0 {
                return Err(SandboxError::io(
                    "AssignProcessToJobObject failed",
                    &std::io::Error::last_os_error(),
                ));
            }
            Ok(())
        }

        pub(crate) fn terminate(&self) {
            // SAFETY: Terminates all processes in this job object.
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for WinJobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: Closing the handle kills all remaining processes via `KILL_ON_JOB_CLOSE`.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = null_mut();
            }
        }
    }

    /// Wrapper around a raw Win32 process handle (used by the in-process AppContainer driver).
    #[derive(Debug)]
    pub(crate) struct Win32Process {
        handle: usize,
        pid: u32,
    }

    impl Win32Process {
        pub(crate) fn new(handle: HANDLE, pid: u32) -> Self {
            Self {
                handle: handle as usize,
                pid,
            }
        }

        pub(crate) const fn pid(&self) -> u32 {
            self.pid
        }

        pub(crate) async fn wait(&self) -> Result<ChildExitStatus> {
            let raw = self.handle;
            let code = tokio::task::spawn_blocking(move || -> std::io::Result<i32> {
                let h = raw as HANDLE;
                // SAFETY: `h` remains open until `Win32Process` is dropped after `wait` completes.
                let wait_rc = unsafe { WaitForSingleObject(h, INFINITE) };
                if wait_rc == u32::MAX {
                    return Err(std::io::Error::last_os_error());
                }
                let mut exit_code: u32 = 0;
                // SAFETY: `h` is a valid process handle.
                let ok = unsafe { GetExitCodeProcess(h, &raw mut exit_code) };
                if ok == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if exit_code == STILL_ACTIVE {
                    return Ok(1);
                }
                Ok(i32::from_ne_bytes(exit_code.to_ne_bytes()))
            })
            .await
            .map_err(|e| SandboxError::driver_error(format!("win32 wait join error: {e}")))?
            .map_err(|e| SandboxError::io("win32 WaitForSingleObject failed", &e))?;

            Ok(ChildExitStatus {
                exit_code: Some(code),
                signal: None,
            })
        }
    }

    impl Drop for Win32Process {
        fn drop(&mut self) {
            if self.handle != 0 {
                // SAFETY: Closing owned process handle.
                unsafe {
                    CloseHandle(self.handle as HANDLE);
                }
                self.handle = 0;
            }
        }
    }
}

#[cfg(windows)]
pub(crate) mod win_pipe {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::sync::mpsc;

    /// Bridges a synchronous anonymous Win32 pipe read handle to `tokio::io::AsyncRead`.
    #[derive(Debug)]
    pub(crate) struct WinAsyncReader {
        rx: mpsc::Receiver<io::Result<Vec<u8>>>,
        pending: Vec<u8>,
        offset: usize,
    }

    impl WinAsyncReader {
        pub(crate) fn new(mut file: File) -> Self {
            let (tx, rx) = mpsc::channel(16);
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match file.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                        Err(e) => {
                            let _ = tx.blocking_send(Err(e));
                            break;
                        }
                    }
                }
            });
            Self {
                rx,
                pending: Vec::new(),
                offset: 0,
            }
        }
    }

    impl AsyncRead for WinAsyncReader {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if this.offset < this.pending.len() {
                let avail = &this.pending[this.offset..];
                let to_copy = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..to_copy]);
                this.offset += to_copy;
                if this.offset >= this.pending.len() {
                    this.pending.clear();
                    this.offset = 0;
                }
                return Poll::Ready(Ok(()));
            }

            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    let to_copy = chunk.len().min(buf.remaining());
                    buf.put_slice(&chunk[..to_copy]);
                    if to_copy < chunk.len() {
                        this.pending = chunk;
                        this.offset = to_copy;
                    }
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Some(Err(e))) => Poll::Ready(Err(e)),
                Poll::Ready(None) => Poll::Ready(Ok(())),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    /// Bridges a synchronous anonymous Win32 pipe write handle to `tokio::io::AsyncWrite`.
    #[derive(Debug)]
    pub(crate) struct WinAsyncWriter {
        tx: Option<mpsc::Sender<Vec<u8>>>,
    }

    impl WinAsyncWriter {
        pub(crate) fn new(mut file: File) -> Self {
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
            std::thread::spawn(move || {
                while let Some(chunk) = rx.blocking_recv() {
                    if file.write_all(&chunk).is_err() {
                        break;
                    }
                }
            });
            Self { tx: Some(tx) }
        }
    }

    impl AsyncWrite for WinAsyncWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let Some(tx) = &self.get_mut().tx else {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stdin closed",
                )));
            };
            match tx.try_send(buf.to_vec()) {
                Ok(()) => Poll::Ready(Ok(buf.len())),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    Poll::Ready(Err(io::Error::new(io::ErrorKind::WouldBlock, "stdin full")))
                }
                Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stdin closed",
                ))),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.get_mut().tx.take();
            Poll::Ready(Ok(()))
        }
    }
}
