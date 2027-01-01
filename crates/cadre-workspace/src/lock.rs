//! Cross-process OS file locking (`flock` on Unix, `LockFileEx` on Windows)
//! paired with in-process async serialization for `cadre-workspace`.
//!
//! Uses direct OS syscalls (`libc::flock` / `windows-sys` `LockFileEx`) so the
//! workspace retains Rust `1.88` MSRV compatibility with zero extra crates.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::cow::{normalize_lexical, strip_verbatim_prefix};
use crate::error::{CancellationToken, WorkspaceError};

/// Maximum backoff interval while polling a contended lock under a timeout or cancel token.
const POLL_BACKOFF_CAP: Duration = Duration::from_millis(25);

/// Initial backoff interval while polling a contended lock under a timeout or cancel token.
const POLL_BACKOFF_INITIAL: Duration = Duration::from_millis(1);

/// Options controlling lock acquisition timeout and cooperative cancellation.
#[derive(Debug, Clone, Default)]
pub struct LockOptions {
    /// Maximum duration to wait for lock acquisition (`None` = wait indefinitely).
    pub timeout: Option<Duration>,
    /// Optional cooperative cancellation token.
    pub cancel: Option<CancellationToken>,
}

/// Process-local registry of async mutexes keyed by normalized lockfile path.
///
/// Uses `Weak` references so completed lock entries are automatically pruned
/// and never leak unboundedly over long-running host processes.
fn in_process_registry() -> &'static Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn get_in_process_mutex(lock_path: &Path) -> Arc<AsyncMutex<()>> {
    let key = normalize_lock_key(lock_path);
    let mut map = in_process_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    // Periodically sweep dead weak entries to keep memory bounded.
    if map.len() > 64 {
        map.retain(|_, v| v.strong_count() > 0);
    }
    let mutex = Arc::new(AsyncMutex::new(()));
    map.insert(key, Arc::downgrade(&mutex));
    mutex
}

fn normalize_lock_key(path: &Path) -> PathBuf {
    let normalized = normalize_lexical(path);
    let mut cursor: &Path = &normalized;
    let mut missing_tail: Vec<OsString> = Vec::new();

    let canonical = loop {
        if let Ok(canon) = fs::canonicalize(cursor).map(strip_verbatim_prefix) {
            let mut full = canon;
            for segment in missing_tail.into_iter().rev() {
                full.push(segment);
            }
            break full;
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) if parent != cursor => {
                missing_tail.push(name.to_os_string());
                cursor = parent;
            }
            _ => break normalized,
        }
    };

    #[cfg(any(target_os = "macos", windows))]
    {
        // Case-insensitive normalization on macOS and Windows so differing path casing
        // shares a single in-process mutex.
        PathBuf::from(canonical.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        canonical
    }
}

/// Derive a safe, fixed-length lockfile path under `locks_dir` for `(namespace, key)`.
///
/// Lock files are hashed with SHA-256 so arbitrary repo paths, branch names, or
/// cache keys can never escape `locks_dir` or violate platform path-length/char limits.
pub fn lock_path_for_key(locks_dir: &Path, namespace: &str, key: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(namespace.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    let digest = hex::encode(hasher.finalize());
    locks_dir.join(format!("{digest}.lock"))
}

fn open_lock_file(path: &Path) -> Result<File, WorkspaceError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let existed = fs::symlink_metadata(parent).is_ok();
        fs::create_dir_all(parent).map_err(|err| {
            WorkspaceError::LockFailed(format!(
                "failed to create lock directory {}: {err}",
                parent.display()
            ))
        })?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        let _ = existed;
    }

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|err| {
        WorkspaceError::LockFailed(format!(
            "failed to open lock file {}: {err}",
            path.display()
        ))
    })
}

#[cfg(unix)]
mod os_lock {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    pub fn lock_exclusive_blocking(file: &File) -> io::Result<()> {
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is a valid open file descriptor owned by `file`.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is a valid open file descriptor owned by `file`.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(true);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(false);
            }
            return Err(err);
        }
    }

    pub fn unlock(file: &File) {
        let fd = file.as_raw_fd();
        // SAFETY: `fd` is a valid open file descriptor owned by `file`.
        let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
    }
}

#[cfg(windows)]
mod os_lock {
    use std::fs::File;
    use std::io;
    use std::mem::zeroed;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, GetLastError};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    pub fn lock_exclusive_blocking(file: &File) -> io::Result<()> {
        let handle = file.as_raw_handle();
        // SAFETY: Zeroed `OVERLAPPED` locks from byte offset 0 across the full range.
        let mut overlapped: OVERLAPPED = unsafe { zeroed() };
        // SAFETY: `handle` is a valid Win32 file handle owned by `file`.
        let ok = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK,
                0,
                u32::MAX,
                u32::MAX,
                &raw mut overlapped,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
        let handle = file.as_raw_handle();
        // SAFETY: Zeroed `OVERLAPPED` locks from byte offset 0 across the full range.
        let mut overlapped: OVERLAPPED = unsafe { zeroed() };
        // SAFETY: `handle` is a valid Win32 file handle owned by `file`.
        let ok = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &raw mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        // SAFETY: Reads thread-local Win32 error code immediately after failed call.
        let code = unsafe { GetLastError() };
        if code == ERROR_LOCK_VIOLATION {
            return Ok(false);
        }
        Err(io::Error::from_raw_os_error(
            i32::try_from(code).unwrap_or(i32::MAX),
        ))
    }

    pub fn unlock(file: &File) {
        let handle = file.as_raw_handle();
        // SAFETY: Zeroed `OVERLAPPED` unlocks the exact range locked above.
        let mut overlapped: OVERLAPPED = unsafe { zeroed() };
        // SAFETY: `handle` is a valid Win32 file handle owned by `file`.
        let _ = unsafe { UnlockFileEx(handle, 0, u32::MAX, u32::MAX, &raw mut overlapped) };
    }
}

/// Synchronous cross-process exclusive OS file lock builder.
#[derive(Debug, Clone)]
pub struct FileLock {
    path: PathBuf,
}

impl FileLock {
    /// Create a file lock targeting `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Borrow the underlying lockfile path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Block the current thread until an exclusive OS file lock is acquired.
    pub fn acquire(&self) -> Result<FileLockGuard, WorkspaceError> {
        let file = open_lock_file(&self.path)?;
        os_lock::lock_exclusive_blocking(&file).map_err(|err| {
            WorkspaceError::LockFailed(format!(
                "failed to acquire OS lock {}: {err}",
                self.path.display()
            ))
        })?;
        Ok(FileLockGuard {
            path: self.path.clone(),
            file,
        })
    }

    /// Attempt to acquire an exclusive OS file lock without blocking.
    ///
    /// Returns `Ok(None)` if another process or open file handle currently holds the lock.
    pub fn try_acquire(&self) -> Result<Option<FileLockGuard>, WorkspaceError> {
        let file = open_lock_file(&self.path)?;
        let acquired = os_lock::try_lock_exclusive(&file).map_err(|err| {
            WorkspaceError::LockFailed(format!(
                "failed to try-acquire OS lock {}: {err}",
                self.path.display()
            ))
        })?;
        if acquired {
            Ok(Some(FileLockGuard {
                path: self.path.clone(),
                file,
            }))
        } else {
            Ok(None)
        }
    }

    /// Acquire an exclusive OS file lock while honoring an optional timeout and cancellation token.
    pub fn acquire_with_options(
        &self,
        opts: &LockOptions,
    ) -> Result<FileLockGuard, WorkspaceError> {
        if opts.timeout.is_none() && opts.cancel.is_none() {
            return self.acquire();
        }

        let deadline = opts.timeout.map(|d| Instant::now() + d);
        let file = open_lock_file(&self.path)?;
        let mut backoff = POLL_BACKOFF_INITIAL;

        loop {
            if let Some(ref cancel) = opts.cancel {
                cancel.check("file lock acquisition")?;
            }
            let acquired = os_lock::try_lock_exclusive(&file).map_err(|err| {
                WorkspaceError::LockFailed(format!(
                    "failed to acquire OS lock {}: {err}",
                    self.path.display()
                ))
            })?;
            if acquired {
                return Ok(FileLockGuard {
                    path: self.path.clone(),
                    file,
                });
            }

            if let Some(limit) = deadline {
                let now = Instant::now();
                if now >= limit {
                    return Err(WorkspaceError::Timeout(format!(
                        "timed out waiting for workspace lock {}",
                        self.path.display()
                    )));
                }
                let remaining = limit.saturating_duration_since(now);
                std::thread::sleep(backoff.min(remaining));
            } else {
                std::thread::sleep(backoff);
            }
            backoff = (backoff.saturating_mul(2)).min(POLL_BACKOFF_CAP);
        }
    }
}

/// RAII guard holding an exclusive OS file lock; unlocks and closes on `Drop`.
///
/// The lock file itself is intentionally retained on disk after unlock so concurrent
/// processes always lock the same inode.
#[derive(Debug)]
pub struct FileLockGuard {
    path: PathBuf,
    file: File,
}

impl FileLockGuard {
    /// Path of the held lockfile.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        os_lock::unlock(&self.file);
    }
}

/// Async cross-process + in-process exclusive lock wrapper.
///
/// Acquires an in-process `tokio::sync::Mutex` first (serializing same-process
/// Tokio tasks cleanly) and then acquires the OS file lock inside
/// `tokio::task::spawn_blocking` so Tokio worker threads are never blocked.
#[derive(Debug, Clone)]
pub struct AsyncFileLock {
    path: PathBuf,
}

impl AsyncFileLock {
    /// Create an async lock targeting `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Create an async lock under `locks_dir` keyed by `(namespace, key)`.
    pub fn for_key(locks_dir: &Path, namespace: &str, key: &str) -> Self {
        Self::new(lock_path_for_key(locks_dir, namespace, key))
    }

    /// Borrow the underlying lockfile path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Acquire both the in-process mutex and the cross-process OS file lock.
    #[tracing::instrument(
        name = "workspace.lock.acquire",
        level = "debug",
        skip(self),
        fields(lock_path = %self.path.display())
    )]
    pub async fn acquire(&self) -> Result<AsyncFileLockGuard, WorkspaceError> {
        self.acquire_with_options(&LockOptions::default()).await
    }

    /// Acquire the lock while honoring timeout and cooperative cancellation.
    #[tracing::instrument(
        name = "workspace.lock.acquire_with_options",
        level = "debug",
        skip(self, opts),
        fields(lock_path = %self.path.display(), timeout_ms = ?opts.timeout.map(|d| d.as_millis()))
    )]
    pub async fn acquire_with_options(
        &self,
        opts: &LockOptions,
    ) -> Result<AsyncFileLockGuard, WorkspaceError> {
        if let Some(ref cancel) = opts.cancel {
            cancel.check("async file lock acquisition")?;
        }

        let started = Instant::now();
        let in_proc_mutex = get_in_process_mutex(&self.path);
        let in_proc_guard = acquire_in_process_mutex(in_proc_mutex, opts, &self.path).await?;

        let remaining_timeout = match opts.timeout {
            Some(total) => {
                let elapsed = started.elapsed();
                if elapsed >= total {
                    return Err(WorkspaceError::Timeout(format!(
                        "timed out waiting for workspace lock {}",
                        self.path.display()
                    )));
                }
                Some(total.saturating_sub(elapsed))
            }
            None => None,
        };

        let blocking_opts = LockOptions {
            timeout: remaining_timeout,
            cancel: opts.cancel.clone(),
        };
        let lock_path = self.path.clone();

        let os_guard = tokio::task::spawn_blocking(move || {
            FileLock::new(lock_path).acquire_with_options(&blocking_opts)
        })
        .await
        .map_err(|err| {
            WorkspaceError::LockFailed(format!("lock acquisition task failed: {err}"))
        })??;

        Ok(AsyncFileLockGuard {
            // Field declaration order matters: `os_guard` is dropped BEFORE `_in_process_guard`.
            os_guard: Some(os_guard),
            _in_process_guard: in_proc_guard,
        })
    }
}

async fn acquire_in_process_mutex(
    mutex: Arc<AsyncMutex<()>>,
    opts: &LockOptions,
    lock_path: &Path,
) -> Result<OwnedMutexGuard<()>, WorkspaceError> {
    match (opts.timeout, &opts.cancel) {
        (None, None) => Ok(mutex.lock_owned().await),
        (Some(timeout), None) => tokio::time::timeout(timeout, mutex.lock_owned())
            .await
            .map_err(|_| {
                WorkspaceError::Timeout(format!(
                    "timed out waiting for in-process lock {}",
                    lock_path.display()
                ))
            }),
        (None, Some(cancel)) => {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(WorkspaceError::Cancelled(
                    "async file lock acquisition".to_owned()
                )),
                guard = mutex.lock_owned() => Ok(guard),
            }
        }
        (Some(timeout), Some(cancel)) => {
            let sleep = tokio::time::sleep(timeout);
            tokio::pin!(sleep);
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(WorkspaceError::Cancelled(
                    "async file lock acquisition".to_owned()
                )),
                () = &mut sleep => Err(WorkspaceError::Timeout(format!(
                    "timed out waiting for in-process lock {}",
                    lock_path.display()
                ))),
                guard = mutex.lock_owned() => Ok(guard),
            }
        }
    }
}

/// RAII guard holding both the OS file lock and the in-process async mutex.
///
/// Rust drops struct fields in declaration order, guaranteeing the OS file lock
/// is released before the next in-process waiter acquires the mutex.
#[derive(Debug)]
pub struct AsyncFileLockGuard {
    os_guard: Option<FileLockGuard>,
    _in_process_guard: OwnedMutexGuard<()>,
}

impl AsyncFileLockGuard {
    /// Path of the held lockfile.
    pub fn path(&self) -> Option<&Path> {
        self.os_guard.as_ref().map(FileLockGuard::path)
    }
}

impl Drop for AsyncFileLockGuard {
    fn drop(&mut self) {
        // Explicitly release the OS lock before `_in_process_guard` drops.
        drop(self.os_guard.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap_or(dir)
    }

    #[test]
    fn sync_file_lock_try_acquire_and_release() {
        let dir = make_temp_dir("cadre-lock-sync");
        let lock_path = dir.join("nested").join("test.lock");
        let lock = FileLock::new(&lock_path);

        let guard = lock.acquire().unwrap();
        assert_eq!(guard.path(), lock_path.as_path());
        assert!(lock.try_acquire().unwrap().is_none());

        drop(guard);
        let guard2 = lock.try_acquire().unwrap();
        assert!(guard2.is_some());
        drop(guard2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_file_lock_honors_timeout_and_cancellation() {
        let dir = make_temp_dir("cadre-lock-timeout");
        let lock_path = dir.join("contended.lock");
        let lock = FileLock::new(&lock_path);

        let held = lock.acquire().unwrap();

        let err = lock
            .acquire_with_options(&LockOptions {
                timeout: Some(Duration::from_millis(40)),
                cancel: None,
            })
            .unwrap_err();
        assert_eq!(err.code(), "WORKSPACE_TIMEOUT");

        let token = CancellationToken::new();
        token.cancel();
        let err = lock
            .acquire_with_options(&LockOptions {
                timeout: Some(Duration::from_secs(5)),
                cancel: Some(token),
            })
            .unwrap_err();
        assert_eq!(err.code(), "WORKSPACE_CANCELLED");

        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn async_file_lock_serializes_in_process_tasks() {
        let dir = make_temp_dir("cadre-lock-async");
        let locks_dir = dir.join("locks");
        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..12 {
            let ldir = locks_dir.clone();
            let active = Arc::clone(&active);
            let max_c = Arc::clone(&max_concurrent);
            let done = Arc::clone(&completed);
            handles.push(tokio::spawn(async move {
                let lock = AsyncFileLock::for_key(&ldir, "seed", "shared-key");
                let _guard = lock.acquire().await.unwrap();
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                done.fetch_add(1, Ordering::SeqCst);
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(completed.load(Ordering::SeqCst), 12);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn async_file_lock_timeout_and_cancel_while_contended() {
        let dir = make_temp_dir("cadre-lock-async-cancel");
        let lock = AsyncFileLock::new(dir.join("busy.lock"));
        let held = lock.acquire().await.unwrap();

        let timeout_err = lock
            .acquire_with_options(&LockOptions {
                timeout: Some(Duration::from_millis(40)),
                cancel: None,
            })
            .await
            .unwrap_err();
        assert_eq!(timeout_err.code(), "WORKSPACE_TIMEOUT");

        let token = CancellationToken::new();
        let cancel_clone = token.clone();
        let waiter = {
            let lock_clone = lock.clone();
            tokio::spawn(async move {
                lock_clone
                    .acquire_with_options(&LockOptions {
                        timeout: Some(Duration::from_secs(10)),
                        cancel: Some(cancel_clone),
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        token.cancel();

        let cancel_err = waiter.await.unwrap().unwrap_err();
        assert_eq!(cancel_err.code(), "WORKSPACE_CANCELLED");

        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Child-process worker invoked by `multiprocess_file_lock_enforces_mutual_exclusion`.
    ///
    /// No-ops cleanly if invoked without the test harness env vars (e.g. `--include-ignored`).
    #[test]
    #[ignore = "helper entry point spawned by multiprocess_file_lock_enforces_mutual_exclusion"]
    fn multiprocess_lock_worker() {
        let Ok(lock_path) = std::env::var("CADRE_LOCK_TEST_LOCKFILE") else {
            return;
        };
        let shared_path = std::env::var("CADRE_LOCK_TEST_SHARED").unwrap();
        let iters: usize = std::env::var("CADRE_LOCK_TEST_ITERS")
            .unwrap()
            .parse()
            .unwrap();

        let lock = FileLock::new(PathBuf::from(lock_path));
        for _ in 0..iters {
            let _guard = lock.acquire().unwrap();
            let current: usize = fs::read_to_string(&shared_path)
                .unwrap_or_else(|_| "0".to_owned())
                .trim()
                .parse()
                .unwrap_or(0);
            // Small sleep inside critical section amplifies race window if lock were broken.
            std::thread::sleep(Duration::from_millis(2));
            fs::write(&shared_path, format!("{}\n", current + 1)).unwrap();
        }
    }

    #[test]
    fn multiprocess_file_lock_enforces_mutual_exclusion() {
        let dir = make_temp_dir("cadre-lock-multiproc");
        let lock_path = dir.join("shared.lock");
        let shared_counter = dir.join("counter.txt");
        fs::write(&shared_counter, "0\n").unwrap();

        let exe = std::env::current_exe().unwrap();
        let workers = 4usize;
        let iters_per_worker = 15usize;

        let mut children = Vec::with_capacity(workers);
        for _ in 0..workers {
            let child = Command::new(&exe)
                .args([
                    "--exact",
                    "lock::tests::multiprocess_lock_worker",
                    "--ignored",
                    "--nocapture",
                ])
                .env("CADRE_LOCK_TEST_LOCKFILE", &lock_path)
                .env("CADRE_LOCK_TEST_SHARED", &shared_counter)
                .env("CADRE_LOCK_TEST_ITERS", iters_per_worker.to_string())
                .spawn()
                .expect("failed to spawn lock worker child process");
            children.push(child);
        }

        for mut child in children {
            let status = child.wait().unwrap();
            assert!(status.success(), "lock worker failed with status {status}");
        }

        let final_count: usize = fs::read_to_string(&shared_counter)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            final_count,
            workers * iters_per_worker,
            "lost updates detected across processes — OS file lock did not enforce mutual exclusion"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_lock_key_canonicalizes_deepest_existing_ancestor() {
        let dir = make_temp_dir("cadre-lock-norm");
        let real_base = dir.join("real");
        fs::create_dir_all(&real_base).unwrap();

        #[cfg(unix)]
        {
            let link_base = dir.join("link");
            std::os::unix::fs::symlink(&real_base, &link_base).unwrap();

            let via_link = link_base.join("not-yet-created/nested/a.lock");
            let via_real = real_base.join("not-yet-created/nested/a.lock");
            let key_before = normalize_lock_key(&via_link);
            assert_eq!(key_before, normalize_lock_key(&via_real));

            fs::create_dir_all(real_base.join("not-yet-created/nested")).unwrap();
            let key_after = normalize_lock_key(&via_link);
            assert_eq!(
                key_before, key_after,
                "lock key must remain stable before and after parent directories are created"
            );
        }

        #[cfg(any(target_os = "macos", windows))]
        {
            let upper = real_base.join("NewDir/MyLock.LOCK");
            let lower = real_base.join("newdir/mylock.lock");
            assert_eq!(normalize_lock_key(&upper), normalize_lock_key(&lower));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn open_lock_file_only_chmods_newly_created_parent_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = make_temp_dir("cadre-lock-chmod");
        let existing_parent = dir.join("existing-shared");
        fs::create_dir_all(&existing_parent).unwrap();
        fs::set_permissions(&existing_parent, fs::Permissions::from_mode(0o755)).unwrap();

        let _g1 = FileLock::new(existing_parent.join("a.lock"))
            .acquire()
            .unwrap();
        assert_eq!(
            fs::metadata(&existing_parent).unwrap().permissions().mode() & 0o777,
            0o755,
            "existing lock parent directory permissions must not be overwritten"
        );

        let new_parent = dir.join("brand-new-locks");
        let _g2 = FileLock::new(new_parent.join("b.lock")).acquire().unwrap();
        assert_eq!(
            fs::metadata(&new_parent).unwrap().permissions().mode() & 0o777,
            0o700,
            "newly created lock parent directory should be restricted to 0o700"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
