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

/// Indicates why teardown is being invoked so hooks can skip redundant cleanup
/// (such as `docker rm -f` after a clean `--rm` container exit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownReason {
    /// The child process exited on its own without cancellation, timeout, or drain timeout.
    CleanExit,
    /// The child was cancelled, timed out, forcibly killed, or dropped while running.
    Forced,
}

/// Teardown callback executed when a `ConfinedChild` exits, is cancelled, times out,
/// or is dropped (e.g., `docker rm -f` or Windows `AppContainer` profile/ACE cleanup).
pub trait TeardownHook: Send + Sync + fmt::Debug {
    fn teardown(&self, reason: TeardownReason);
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
            if let Some(raw_handle) = child.raw_handle()
                && let Err(err) = job.assign_raw_handle(raw_handle)
            {
                if win_job::is_handle_signaled(raw_handle) {
                    tracing::debug!(
                        pid,
                        error = %err,
                        "child exited before AssignProcessToJobObject; skipping job assignment"
                    );
                } else {
                    let _ = child.start_kill();
                    return Err(err);
                }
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
        self.run_teardown_async(TeardownReason::Forced).await;
        Ok(())
    }

    /// Waits for the child to exit while honoring cancellation and three-axis timeouts.
    ///
    /// Terminates any lingering process-group descendants, runs teardown hooks off the
    /// async executor, and removes the scratch directory once the process finishes.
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
                self.run_teardown_async(TeardownReason::Forced).await;
                self.scratch.take();
                return Err(SandboxError::cancelled("confined child was cancelled"));
            }
            axis = timeout.wait_expired() => {
                self.terminate_tree(grace).await;
                self.run_teardown_async(TeardownReason::Forced).await;
                self.scratch.take();
                return Err(SandboxError::timeout(format!(
                    "confined child exceeded {axis:?} timeout"
                )));
            }
        };

        self.cleanup_lingering_descendants_after_exit();
        self.run_teardown_async(TeardownReason::CleanExit).await;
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

        // Bounded concurrent post-exit pipe drain: await both stdout and stderr under a
        // single deadline so one hung stream never discards already-ready output on the
        // other, and explicitly abort any unfinished drain task on timeout.
        let drain_timed_out = drain_pipe_tasks(stdout_task, stderr_task, drain_limit).await;

        // Always terminate any lingering process-group / Job Object descendants (including
        // background grandchildren that closed stdio before the direct child exited).
        self.cleanup_lingering_descendants_after_exit();

        let reason = if cancelled || timed_out.is_some() || drain_timed_out {
            TeardownReason::Forced
        } else {
            TeardownReason::CleanExit
        };
        self.run_teardown_async(reason).await;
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
            self.cleanup_lingering_descendants_after_exit();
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
            }
            if let Some(pid) = self.pid {
                // Direct child has been reaped; signal ONLY the process group (`-pgid`)
                // so we never target a reused PID.
                kill_unix_group_only(pid, libc::SIGKILL);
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

    /// Cleans up any remaining process-group or Job Object descendants AFTER the direct
    /// child has already been reaped, without falling back to signalling a potentially
    /// reused direct PID.
    fn cleanup_lingering_descendants_after_exit(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            kill_unix_group_only(pid, libc::SIGKILL);
        }

        #[cfg(windows)]
        match &mut self.backend {
            ChildBackend::Tokio { job, .. } => {
                if let Some(j) = job {
                    j.terminate();
                }
            }
            ChildBackend::Win32 { job, .. } => {
                job.terminate();
            }
        }
    }

    async fn run_teardown_async(&mut self, reason: TeardownReason) {
        if let Some(hook) = self.teardown.take() {
            let _ = tokio::task::spawn_blocking(move || hook.teardown(reason)).await;
        }
    }

    fn run_teardown_on_drop(&mut self) {
        if let Some(hook) = self.teardown.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                drop(handle.spawn_blocking(move || hook.teardown(TeardownReason::Forced)));
            } else {
                hook.teardown(TeardownReason::Forced);
            }
        }
    }
}

impl Drop for ConfinedChild {
    fn drop(&mut self) {
        if !self.terminated {
            self.force_kill_tree_now();
            self.terminated = true;
        }
        self.run_teardown_on_drop();
        if let Some(scratch) = self.scratch.take() {
            drop(scratch);
        }
    }
}

async fn drain_pipe_tasks(
    mut stdout_task: Option<tokio::task::JoinHandle<()>>,
    mut stderr_task: Option<tokio::task::JoinHandle<()>>,
    drain_limit: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + drain_limit;

    let stdout_fut = async {
        if let Some(handle) = stdout_task.as_mut() {
            let _ = handle.await;
        }
    };
    let stderr_fut = async {
        if let Some(handle) = stderr_task.as_mut() {
            let _ = handle.await;
        }
    };

    if tokio::time::timeout_at(deadline, async {
        tokio::join!(stdout_fut, stderr_fut);
    })
    .await
    .is_err()
    {
        if let Some(handle) = stdout_task.take()
            && !handle.is_finished()
        {
            handle.abort();
        }
        if let Some(handle) = stderr_task.take()
            && !handle.is_finished()
        {
            handle.abort();
        }
        true
    } else {
        false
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
        // Fallback to signalling the direct PID while it is still live and unreaped.
        // SAFETY: `group_id` is positive.
        let _ = unsafe { libc::kill(group_id, sig) };
    }
}

#[cfg(unix)]
fn kill_unix_group_only(pid: u32, sig: i32) {
    let Ok(group_id) = libc::pid_t::try_from(pid) else {
        return;
    };
    if group_id <= 0 {
        return;
    }
    // SAFETY: `kill(-group_id, sig)` targets only the child's process group (`-pgid`)
    // and never falls back to signalling a potentially reused direct PID.
    let _ = unsafe { libc::kill(-group_id, sig) };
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

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_output_is_preserved_when_stdout_drain_times_out() {
        let base = std::env::temp_dir().join(format!("cadre-drain-both-{}", Uuid::new_v4()));
        let scratch = InvocationScratch::create(&base, &[]).unwrap();

        // Grandchild keeps stdout open while stderr closes immediately after writing.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("echo stderr-msg >&2; echo stdout-msg; (sleep 30 2>/dev/null) &");

        let policy = TimeoutPolicy {
            post_exit_drain_ms: 150,
            ..TimeoutPolicy::default()
        };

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
        assert_eq!(output.exit_code, Some(0));
        assert!(output.stdout.contains("stdout-msg"));
        assert!(
            output.stderr.contains("stderr-msg"),
            "stderr was discarded when stdout hung: stderr={:?}",
            output.stderr
        );

        let _ = remove_tree_force(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_normal_exit_kills_detached_grandchild_that_closed_stdio() {
        let base = std::env::temp_dir().join(format!("cadre-orphan-{}", Uuid::new_v4()));
        let scratch = InvocationScratch::create(&base, &[]).unwrap();
        let pid_file = base.join("grandchild.pid");

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!(
            "(sleep 60 </dev/null >/dev/null 2>&1) & echo $! > '{}'",
            pid_file.display()
        ));

        let child = ConfinedChild::spawn_tokio_command(
            &mut cmd,
            false,
            scratch,
            None,
            CancellationToken::new(),
            TimeoutPolicy::default(),
        )
        .unwrap();

        let output = child.wait_with_output(None, 4096).await.unwrap();
        assert_eq!(output.exit_code, Some(0));

        let gc_pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid written")
            .trim()
            .parse()
            .expect("valid pid");

        let mut alive = true;
        for _ in 0..25 {
            // SAFETY: `kill(pid, 0)` probes liveness without delivering a signal.
            if unsafe { libc::kill(gc_pid, 0) } != 0 {
                alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !alive,
            "detached grandchild PID {gc_pid} survived normal child exit!"
        );

        let _ = remove_tree_force(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn teardown_hook_receives_clean_vs_forced_reason_off_executor() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct RecordingHook {
            clean_calls: Arc<AtomicUsize>,
            forced_calls: Arc<AtomicUsize>,
        }

        impl TeardownHook for RecordingHook {
            fn teardown(&self, reason: TeardownReason) {
                match reason {
                    TeardownReason::CleanExit => {
                        self.clean_calls.fetch_add(1, Ordering::SeqCst);
                    }
                    TeardownReason::Forced => {
                        self.forced_calls.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }

        let clean_calls = Arc::new(AtomicUsize::new(0));
        let forced_calls = Arc::new(AtomicUsize::new(0));
        let base = std::env::temp_dir().join(format!("cadre-teardown-{}", Uuid::new_v4()));

        // Clean exit.
        let scratch1 = InvocationScratch::create(&base, &[]).unwrap();
        let mut cmd1 = Command::new("/bin/sh");
        cmd1.arg("-c").arg("exit 0");
        let child1 = ConfinedChild::spawn_tokio_command(
            &mut cmd1,
            false,
            scratch1,
            Some(Box::new(RecordingHook {
                clean_calls: Arc::clone(&clean_calls),
                forced_calls: Arc::clone(&forced_calls),
            })),
            CancellationToken::new(),
            TimeoutPolicy::default(),
        )
        .unwrap();
        let out1 = child1.wait_with_output(None, 4096).await.unwrap();
        assert_eq!(out1.exit_code, Some(0));
        assert_eq!(clean_calls.load(Ordering::SeqCst), 1);
        assert_eq!(forced_calls.load(Ordering::SeqCst), 0);

        // Cancelled exit.
        let scratch2 = InvocationScratch::create(&base, &[]).unwrap();
        let mut cmd2 = Command::new("/bin/sh");
        cmd2.arg("-c").arg("sleep 30");
        let cancel = CancellationToken::new();
        let child2 = ConfinedChild::spawn_tokio_command(
            &mut cmd2,
            false,
            scratch2,
            Some(Box::new(RecordingHook {
                clean_calls: Arc::clone(&clean_calls),
                forced_calls: Arc::clone(&forced_calls),
            })),
            cancel.clone(),
            TimeoutPolicy {
                kill_grace_ms: 50,
                ..TimeoutPolicy::default()
            },
        )
        .unwrap();
        cancel.cancel();
        let out2 = child2.wait_with_output(None, 4096).await.unwrap();
        assert!(out2.cancelled);
        assert_eq!(clean_calls.load(Ordering::SeqCst), 1);
        assert_eq!(forced_calls.load(Ordering::SeqCst), 1);

        let _ = remove_tree_force(&base);
    }

    #[tokio::test]
    async fn win_async_writer_applies_backpressure_and_flushes_large_payload() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SlowWriter {
            buf: Arc<Mutex<Vec<u8>>>,
            flushed: Arc<AtomicBool>,
        }

        impl Write for SlowWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                // Slow enough to fill the 16-slot mpsc queue and exercise Poll::Pending.
                std::thread::sleep(Duration::from_millis(2));
                self.buf.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushed.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let flushed = Arc::new(AtomicBool::new(false));
        let mut writer = win_pipe::WinAsyncWriter::from_writer(SlowWriter {
            buf: Arc::clone(&buf),
            flushed: Arc::clone(&flushed),
        });

        let mut expected = Vec::new();
        // Write 40 separate chunks (> 16 channel capacity) to trigger backpressure.
        for i in 0u8..40 {
            let chunk = vec![i; 64];
            expected.extend_from_slice(&chunk);
            writer
                .write_all(&chunk)
                .await
                .expect("write_all must not fail with WouldBlock under backpressure");
        }

        writer
            .flush()
            .await
            .expect("flush must wait for queued writes");
        assert!(flushed.load(Ordering::SeqCst));
        assert_eq!(*buf.lock().unwrap(), expected);

        writer.shutdown().await.expect("shutdown must succeed");
    }
}

#[cfg(windows)]
pub(crate) mod win_job {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::Arc;

    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, STILL_ACTIVE, WAIT_FAILED, WAIT_OBJECT_0,
    };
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

    /// Returns `true` when `process_handle` is already signaled (process has exited).
    pub(crate) fn is_handle_signaled(process_handle: *mut c_void) -> bool {
        // SAFETY: `process_handle` is a valid live handle; timeout `0` performs a non-blocking poll.
        unsafe { WaitForSingleObject(process_handle, 0) == WAIT_OBJECT_0 }
    }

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
            let handle = unsafe { CreateJobObjectW(null(), null()) };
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

    /// Reference-counted Win32 handle wrapper ensuring `CloseHandle` only runs after
    /// both `Win32Process` and any in-flight `spawn_blocking` waiters finish.
    #[derive(Debug)]
    struct OwnedWinHandle(HANDLE);

    // SAFETY: Win32 process handles can be waited on and closed from any thread.
    unsafe impl Send for OwnedWinHandle {}
    unsafe impl Sync for OwnedWinHandle {}

    impl Drop for OwnedWinHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Closing owned handle once the last `Arc` reference drops.
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    /// Wrapper around a raw Win32 process handle (used by the in-process AppContainer driver).
    #[derive(Debug)]
    pub(crate) struct Win32Process {
        handle: Arc<OwnedWinHandle>,
        pid: u32,
    }

    impl Win32Process {
        pub(crate) fn new(handle: HANDLE, pid: u32) -> Self {
            Self {
                handle: Arc::new(OwnedWinHandle(handle)),
                pid,
            }
        }

        pub(crate) const fn pid(&self) -> u32 {
            self.pid
        }

        pub(crate) async fn wait(&self) -> Result<ChildExitStatus> {
            let handle = Arc::clone(&self.handle);
            let code = tokio::task::spawn_blocking(move || -> std::io::Result<i32> {
                let h = handle.0;
                // SAFETY: `Arc<OwnedWinHandle>` keeps `h` open until this blocking call completes.
                let wait_rc = unsafe { WaitForSingleObject(h, INFINITE) };
                if wait_rc == WAIT_FAILED {
                    return Err(std::io::Error::last_os_error());
                }
                let mut exit_code: u32 = 0;
                // SAFETY: `h` is kept alive by `handle`.
                let ok = unsafe { GetExitCodeProcess(h, &raw mut exit_code) };
                if ok == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if exit_code == STILL_ACTIVE.cast_unsigned() {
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
}

#[cfg(any(windows, test))]
pub(crate) mod win_pipe {
    #[cfg(windows)]
    use std::fs::File;
    use std::future::Future;
    use std::io::{self, Read, Write};
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::sync::PollSender;

    /// Bridges a synchronous anonymous Win32 pipe read handle to `tokio::io::AsyncRead`.
    #[derive(Debug)]
    pub(crate) struct WinAsyncReader {
        rx: mpsc::Receiver<io::Result<Vec<u8>>>,
        pending: Vec<u8>,
        offset: usize,
    }

    impl WinAsyncReader {
        #[cfg(windows)]
        pub(crate) fn new(file: File) -> Self {
            Self::from_reader(file)
        }

        #[cfg_attr(not(windows), allow(dead_code))]
        pub(crate) fn from_reader<R: Read + Send + 'static>(mut reader: R) -> Self {
            let (tx, rx) = mpsc::channel(16);
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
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

    #[derive(Debug)]
    enum WriteCmd {
        Data(Vec<u8>),
        Flush(oneshot::Sender<io::Result<()>>),
    }

    /// Bridges a synchronous anonymous Win32 pipe write handle to `tokio::io::AsyncWrite`
    /// with proper `Poll::Pending` backpressure and flush synchronization.
    #[derive(Debug)]
    pub(crate) struct WinAsyncWriter {
        tx: PollSender<WriteCmd>,
        flush_rx: Option<oneshot::Receiver<io::Result<()>>>,
        closed: bool,
    }

    impl WinAsyncWriter {
        #[cfg(windows)]
        pub(crate) fn new(file: File) -> Self {
            Self::from_writer(file)
        }

        pub(crate) fn from_writer<W: Write + Send + 'static>(mut writer: W) -> Self {
            let (tx, mut rx) = mpsc::channel::<WriteCmd>(16);
            std::thread::spawn(move || {
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        WriteCmd::Data(chunk) => {
                            if writer.write_all(&chunk).is_err() {
                                break;
                            }
                        }
                        WriteCmd::Flush(reply) => {
                            let res = writer.flush();
                            let failed = res.is_err();
                            let _ = reply.send(res);
                            if failed {
                                break;
                            }
                        }
                    }
                }
            });
            Self {
                tx: PollSender::new(tx),
                flush_rx: None,
                closed: false,
            }
        }
    }

    impl AsyncWrite for WinAsyncWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            if this.closed {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stdin closed",
                )));
            }
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            match this.tx.poll_reserve(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stdin closed",
                ))),
                Poll::Ready(Ok(())) => match this.tx.send_item(WriteCmd::Data(buf.to_vec())) {
                    Ok(()) => Poll::Ready(Ok(buf.len())),
                    Err(_) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "stdin closed",
                    ))),
                },
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if this.flush_rx.is_none() {
                if this.closed {
                    return Poll::Ready(Ok(()));
                }
                match this.tx.poll_reserve(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(_)) => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "stdin closed",
                        )));
                    }
                    Poll::Ready(Ok(())) => {
                        let (ftx, frx) = oneshot::channel();
                        if this.tx.send_item(WriteCmd::Flush(ftx)).is_err() {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "stdin closed",
                            )));
                        }
                        this.flush_rx = Some(frx);
                    }
                }
            }

            let Some(rx) = this.flush_rx.as_mut() else {
                return Poll::Ready(Ok(()));
            };
            match Pin::new(rx).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(res)) => {
                    this.flush_rx = None;
                    Poll::Ready(res)
                }
                Poll::Ready(Err(_)) => {
                    this.flush_rx = None;
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "stdin closed",
                    )))
                }
            }
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if !self.closed {
                match self.as_mut().poll_flush(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(res) => {
                        let this = self.get_mut();
                        this.closed = true;
                        this.tx.abort_send();
                        this.tx.close();
                        return Poll::Ready(res);
                    }
                }
            }
            Poll::Ready(Ok(()))
        }
    }
}
