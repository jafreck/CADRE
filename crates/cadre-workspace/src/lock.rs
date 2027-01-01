//! Cross-process, async-safe advisory file locking (`flock` on Unix, `LockFileEx` on Windows).
//!
//! Uses non-blocking OS lock probes combined with bounded exponential backoff so
//! Tokio worker threads are never blocked and cancellation/timeouts resolve promptly.
//! Lock files are intentionally never unlinked on unlock to avoid inode-unlink races.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cadre_sandbox::canonicalize_or_normalize;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::{Result, WorkspaceError};

/// Default timeout for acquiring an `AsyncFileLock`.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(60);

const INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Exclusive cross-process advisory file lock released automatically on drop.
#[derive(Debug)]
pub struct AsyncFileLock {
    path: PathBuf,
    file: Option<File>,
}

impl AsyncFileLock {
    /// Acquires an exclusive advisory lock at `path` asynchronously without blocking
    /// the Tokio runtime thread.
    ///
    /// - `timeout`: maximum time to wait (`None` uses [`DEFAULT_LOCK_TIMEOUT`]).
    /// - `cancel`: optional cancellation token checked before and between retries.
    pub async fn acquire(
        path: impl AsRef<Path>,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self> {
        let lock_path = canonicalize_or_normalize(path.as_ref())?;
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(WorkspaceError::cancelled(format!(
                "lock acquisition cancelled for {}",
                lock_path.display()
            )));
        }

        let file = open_lock_file(&lock_path).await?;
        let timeout_dur = timeout.unwrap_or(DEFAULT_LOCK_TIMEOUT);
        let deadline = Instant::now().checked_add(timeout_dur);
        let mut backoff = INITIAL_POLL_INTERVAL;

        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(WorkspaceError::cancelled(format!(
                    "lock acquisition cancelled for {}",
                    lock_path.display()
                )));
            }

            match try_lock_exclusive(&file) {
                Ok(true) => {
                    return Ok(Self {
                        path: lock_path,
                        file: Some(file),
                    });
                }
                Ok(false) => {}
                Err(err) => {
                    return Err(WorkspaceError::io(
                        format!("failed to acquire lock {}", lock_path.display()),
                        &err,
                    ));
                }
            }

            let sleep_dur = if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return Err(WorkspaceError::lock_timeout(format!(
                        "timed out after {}ms waiting for lock {}",
                        timeout_dur.as_millis(),
                        lock_path.display()
                    )));
                }
                let remaining = dl.saturating_duration_since(now);
                backoff.min(remaining)
            } else {
                backoff
            };

            backoff = (backoff.saturating_mul(2)).min(MAX_POLL_INTERVAL);

            if let Some(token) = cancel {
                tokio::select! {
                    biased;
                    () = token.cancelled() => {
                        return Err(WorkspaceError::cancelled(format!(
                            "lock acquisition cancelled for {}",
                            lock_path.display()
                        )));
                    }
                    () = tokio::time::sleep(sleep_dur) => {}
                }
            } else {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    /// Attempts to acquire an exclusive advisory lock immediately without waiting.
    ///
    /// Returns `Ok(Some(lock))` if acquired, or `Ok(None)` if currently held by another
    /// handle or process.
    pub async fn try_acquire(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let lock_path = canonicalize_or_normalize(path.as_ref())?;
        let file = open_lock_file(&lock_path).await?;
        match try_lock_exclusive(&file) {
            Ok(true) => Ok(Some(Self {
                path: lock_path,
                file: Some(file),
            })),
            Ok(false) => Ok(None),
            Err(err) => Err(WorkspaceError::io(
                format!("failed to probe lock {}", lock_path.display()),
                &err,
            )),
        }
    }

    /// Path to the underlying lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Explicitly unlocks and closes the lock file, surfacing any OS unlock error.
    pub fn unlock(mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            unlock_file(&file).map_err(|err| {
                WorkspaceError::io(format!("failed to unlock {}", self.path.display()), &err)
            })?;
        }
        Ok(())
    }
}

impl Drop for AsyncFileLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = unlock_file(&file);
        }
    }
}

async fn open_lock_file(lock_path: &Path) -> Result<File> {
    if let Some(parent) = lock_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|err| {
            WorkspaceError::io(
                format!("failed to create lock directory {}", parent.display()),
                &err,
            )
        })?;
    }

    let path_owned = lock_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path_owned)
    })
    .await
    .map_err(|err| {
        WorkspaceError::io(
            format!("lock open task failed: {err}"),
            &io::Error::other(err),
        )
    })?
    .map_err(|err| {
        WorkspaceError::io(
            format!("failed to open lock file {}", lock_path.display()),
            &err,
        )
    })
}

#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let fd = file.as_raw_fd();
    loop {
        // SAFETY: `fd` is a valid open file descriptor borrowed from `file`, and
        // `LOCK_EX | LOCK_NB` performs a non-blocking advisory lock operation.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::EINTR => {}
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => return Ok(false),
            _ => return Err(err),
        }
    }
}

#[cfg(unix)]
fn unlock_file(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;

    let fd = file.as_raw_fd();
    loop {
        // SAFETY: `fd` is a valid open file descriptor borrowed from `file`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_UN) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINTR) {
            return Err(err);
        }
    }
}

#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: `OVERLAPPED` is a plain C struct where zero-initialization represents offset 0.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: `handle` is valid for the duration of this call and `overlapped` is initialized.
    let ok = unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &raw mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code)
            if code == i32::try_from(ERROR_LOCK_VIOLATION).unwrap_or(-1)
                || code == i32::try_from(ERROR_IO_PENDING).unwrap_or(-1) =>
        {
            Ok(false)
        }
        _ => Err(err),
    }
}

#[cfg(windows)]
fn unlock_file(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: `OVERLAPPED` is a plain C struct where zero-initialization represents offset 0.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    // SAFETY: `handle` is valid for the duration of this call and `overlapped` is initialized.
    let ok = unsafe { UnlockFileEx(handle, 0, 1, 0, &raw mut overlapped) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::WorkspaceErrorCode;
    use cadre_sandbox::remove_tree_force;
    use uuid::Uuid;

    fn temp_lock_path(label: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("cadre-lock-test-{label}-{}", Uuid::new_v4()));
        let lock = dir.join("nested").join("test.lock");
        (dir, lock)
    }

    #[tokio::test]
    async fn try_acquire_enforces_mutual_exclusion() {
        let (dir, lock_path) = temp_lock_path("mutex");

        let guard1 = AsyncFileLock::try_acquire(&lock_path)
            .await
            .unwrap()
            .expect("first lock should succeed");
        assert!(guard1.path().ends_with("test.lock"));

        let probe = AsyncFileLock::try_acquire(&lock_path).await.unwrap();
        assert!(probe.is_none(), "second lock must fail while first is held");

        guard1.unlock().unwrap();

        let guard2 = AsyncFileLock::try_acquire(&lock_path)
            .await
            .unwrap()
            .expect("lock should succeed after unlock");
        drop(guard2);

        let _ = remove_tree_force(&dir);
    }

    #[tokio::test]
    async fn acquire_waits_for_release() {
        let (dir, lock_path) = temp_lock_path("wait");

        let guard1 = AsyncFileLock::acquire(&lock_path, Some(Duration::from_secs(2)), None)
            .await
            .unwrap();

        let lock_clone = lock_path.clone();
        let waiter = tokio::spawn(async move {
            AsyncFileLock::acquire(&lock_clone, Some(Duration::from_secs(2)), None).await
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        drop(guard1);

        let guard2 = waiter.await.unwrap().expect("waiter should acquire lock");
        drop(guard2);

        let _ = remove_tree_force(&dir);
    }

    #[tokio::test]
    async fn acquire_times_out_when_contended() {
        let (dir, lock_path) = temp_lock_path("timeout");

        let _guard = AsyncFileLock::acquire(&lock_path, Some(Duration::from_secs(2)), None)
            .await
            .unwrap();

        let err = AsyncFileLock::acquire(&lock_path, Some(Duration::from_millis(60)), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, WorkspaceErrorCode::LockTimeout);

        let _ = remove_tree_force(&dir);
    }

    #[tokio::test]
    async fn acquire_cancels_promptly() {
        let (dir, lock_path) = temp_lock_path("cancel");

        let _guard = AsyncFileLock::acquire(&lock_path, Some(Duration::from_secs(2)), None)
            .await
            .unwrap();

        let token = CancellationToken::new();
        let token_clone = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            token_clone.cancel();
        });

        let start = Instant::now();
        let err = AsyncFileLock::acquire(&lock_path, Some(Duration::from_secs(5)), Some(&token))
            .await
            .unwrap_err();
        assert_eq!(err.code, WorkspaceErrorCode::Cancelled);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "cancellation should abort promptly, took {:?}",
            start.elapsed()
        );

        let _ = remove_tree_force(&dir);
    }
}
