//! Native Copy-on-Write (`CowFs`) filesystem primitives and tree utilities.
//!
//! - **macOS:** Single-syscall `clonefile(2)` (`CLONE_NOFOLLOW`) directory/file clone with
//!   graceful fallback on [`ReflinkMode::Auto`].
//! - **Linux:** Iterative recursive walk preserving directories, permissions, symlinks
//!   (without following), and timestamps, cloning regular files via `ioctl(FICLONE)`
//!   with fallback copy on [`ReflinkMode::Auto`].
//! - **Windows & other platforms:** Iterative recursive copy preserving symlinks,
//!   permissions, and timestamps; rejects [`ReflinkMode::Always`] with
//!   [`WorkspaceError::CowFailed`].

use std::borrow::Cow;
use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::error::{CancellationToken, WorkspaceError};

/// Default timeout applied to Copy-on-Write directory clones (30 seconds).
pub const DEFAULT_CLONE_TIMEOUT: Duration = Duration::from_secs(30);

/// Reflink enforcement policy for [`CowFs`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReflinkMode {
    /// Attempt native OS copy-on-write first and gracefully fall back to a
    /// regular recursive copy when reflinks are unsupported by the OS or filesystem.
    #[default]
    Auto,
    /// Require true OS copy-on-write reflinks; fail with [`WorkspaceError::CowFailed`]
    /// if native copy-on-write is unavailable.
    Always,
}

/// Options controlling [`CowFs::clone_dir`] and [`CowFs::clone_file`].
#[derive(Debug, Clone)]
pub struct CloneOptions {
    /// Reflink enforcement mode (default: [`ReflinkMode::Auto`]).
    pub reflink_mode: ReflinkMode,
    /// Maximum wall-clock duration for the clone operation (`None` = unlimited).
    pub timeout: Option<Duration>,
    /// Optional cooperative cancellation token checked during traversal.
    pub cancel: Option<CancellationToken>,
}

impl Default for CloneOptions {
    fn default() -> Self {
        Self {
            reflink_mode: ReflinkMode::Auto,
            timeout: Some(DEFAULT_CLONE_TIMEOUT),
            cancel: None,
        }
    }
}

/// Result returned by [`CowFs::clone_dir`] and [`CowFs::clone_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneOutcome {
    /// `true` iff every cloned entry used native OS Copy-on-Write reflinks without falling back.
    pub used_cow: bool,
}

/// Strip the Windows `\\?\` or `\\?\UNC\` extended-length verbatim prefix if present.
pub(crate) fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    let stripped = strip_verbatim_prefix_str(&raw);
    match stripped {
        Cow::Borrowed(s) if s.len() == raw.len() => path,
        other => PathBuf::from(other.into_owned()),
    }
}

fn strip_verbatim_prefix_str(raw: &str) -> Cow<'_, str> {
    if raw
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"\\?\UNC\"))
    {
        Cow::Owned(format!(r"\\{}", &raw[8..]))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        Cow::Borrowed(rest)
    } else {
        Cow::Borrowed(raw)
    }
}

/// Lexically normalize `path` to an absolute path without touching the filesystem.
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    strip_verbatim_prefix(normalized)
}

/// Canonicalize `path` when it exists (stripping Windows verbatim prefixes),
/// otherwise fall back to lexical absolute normalization.
pub fn canonical_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).map_or_else(|_| normalize_lexical(path), strip_verbatim_prefix)
}

/// Returns `true` iff `dir` exists, is a real directory (not a symlink), and its
/// canonical real path matches its lexical normalized path (no symlink ancestors).
pub fn assert_canonical_real_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let Ok(canon) = fs::canonicalize(dir).map(strip_verbatim_prefix) else {
        return false;
    };
    let lexical = normalize_lexical(dir);
    #[cfg(windows)]
    {
        canon
            .to_string_lossy()
            .eq_ignore_ascii_case(&lexical.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        canon == lexical
    }
}

/// Recursively restore owner write/traverse permissions on directories and files
/// so subsequent deletion succeeds even on read-only trees (e.g., `.git/objects`,
/// Go module caches, or `node_modules`), without following symlinks.
pub fn make_tree_removable(root: &Path) {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return;
    };
    if root_meta.file_type().is_symlink() {
        return;
    }
    if !root_meta.is_dir() {
        if root_meta.is_file() {
            make_file_writable(root, &root_meta);
        }
        return;
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(current_dir) = stack.pop() {
        make_dir_writable(&current_dir);
        let Ok(entries) = fs::read_dir(&current_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry_path);
            } else if meta.is_file() {
                make_file_writable(&entry_path, &meta);
            }
        }
    }
}

#[cfg(unix)]
fn make_dir_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
#[allow(clippy::permissions_set_readonly_false)]
fn make_dir_writable(path: &Path) {
    if let Ok(mut perms) = fs::metadata(path).map(|m| m.permissions()) {
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

#[cfg(unix)]
fn make_file_writable(path: &Path, meta: &fs::Metadata) {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode();
    if (mode & 0o200) == 0 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200));
    }
}

#[cfg(not(unix))]
#[allow(clippy::permissions_set_readonly_false)]
fn make_file_writable(path: &Path, meta: &fs::Metadata) {
    let mut perms = meta.permissions();
    if perms.readonly() {
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

/// Remove a file, symlink, or directory tree (restoring read-only permissions if needed).
pub(crate) fn remove_tree_sync(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        make_file_writable(path, &meta);
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            // On Windows, a directory symlink is removed via `remove_dir`.
            #[cfg(windows)]
            Err(_) if meta.file_type().is_symlink() => fs::remove_dir(path),
            Err(err) => Err(err),
        }
    } else {
        if fs::remove_dir_all(path).is_ok() {
            return Ok(());
        }
        make_tree_removable(path);
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn path_exists_lstat(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn check_budget(
    deadline: Option<Instant>,
    cancel: Option<&CancellationToken>,
    op: &str,
) -> Result<(), WorkspaceError> {
    if let Some(tok) = cancel {
        tok.check(op)?;
    }
    if let Some(limit) = deadline
        && Instant::now() >= limit
    {
        return Err(WorkspaceError::Timeout(format!(
            "{op} exceeded timeout budget"
        )));
    }
    Ok(())
}

/// Native Copy-on-Write filesystem operations.
#[derive(Debug, Clone, Copy, Default)]
pub struct CowFs;

impl CowFs {
    /// Clone directory `src` into `dest` using native OS Copy-on-Write when available.
    ///
    /// - If `dest` does not exist, it is created (on macOS via a single `clonefile(2)` syscall).
    /// - If `dest` already exists as a directory, entries from `src` are merged into `dest`
    ///   while preserving unrelated pre-existing entries in `dest`.
    /// - If `dest` was created by this call and cloning fails, times out, or is cancelled,
    ///   the partial `dest` directory is cleaned up before returning the error.
    #[tracing::instrument(
        name = "workspace.cow.clone_dir",
        level = "debug",
        skip(opts),
        fields(
            src = %src.display(),
            dest = %dest.display(),
            reflink_mode = ?opts.reflink_mode
        )
    )]
    pub async fn clone_dir(
        src: &Path,
        dest: &Path,
        opts: &CloneOptions,
    ) -> Result<CloneOutcome, WorkspaceError> {
        let src = normalize_lexical(src);
        let dest = normalize_lexical(dest);
        let opts = opts.clone();

        tokio::task::spawn_blocking(move || clone_dir_sync(&src, &dest, &opts))
            .await
            .map_err(|err| WorkspaceError::CowFailed(format!("clone_dir task failed: {err}")))?
    }

    /// Clone a single regular file `src` to `dest` using native OS Copy-on-Write when available.
    #[tracing::instrument(
        name = "workspace.cow.clone_file",
        level = "debug",
        skip(opts),
        fields(
            src = %src.display(),
            dest = %dest.display(),
            reflink_mode = ?opts.reflink_mode
        )
    )]
    pub async fn clone_file(
        src: &Path,
        dest: &Path,
        opts: &CloneOptions,
    ) -> Result<CloneOutcome, WorkspaceError> {
        let src = normalize_lexical(src);
        let dest = normalize_lexical(dest);
        let opts = opts.clone();

        tokio::task::spawn_blocking(move || clone_file_sync(&src, &dest, &opts))
            .await
            .map_err(|err| WorkspaceError::CowFailed(format!("clone_file task failed: {err}")))?
    }
}

fn clone_dir_sync(
    src: &Path,
    dest: &Path,
    opts: &CloneOptions,
) -> Result<CloneOutcome, WorkspaceError> {
    let deadline = opts.timeout.map(|d| Instant::now() + d);
    let cancel = opts.cancel.as_ref();
    check_budget(deadline, cancel, "cow clone_dir")?;

    let src_meta = fs::metadata(src).map_err(|err| {
        WorkspaceError::CowFailed(format!(
            "source directory {} is inaccessible: {err}",
            src.display()
        ))
    })?;
    if !src_meta.is_dir() {
        return Err(WorkspaceError::CowFailed(format!(
            "source path {} is not a directory",
            src.display()
        )));
    }

    let dest_existed = path_exists_lstat(dest);
    if dest_existed {
        let dest_meta = fs::symlink_metadata(dest).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "destination {} metadata failed: {err}",
                dest.display()
            ))
        })?;
        if dest_meta.file_type().is_symlink() || !dest_meta.is_dir() {
            return Err(WorkspaceError::CowFailed(format!(
                "destination {} exists and is not a real directory",
                dest.display()
            )));
        }
    }

    let result = clone_dir_platform(src, dest, dest_existed, opts, deadline, cancel);
    if result.is_err() && !dest_existed {
        let _ = remove_tree_sync(dest);
    }
    result
}

#[cfg(target_os = "macos")]
fn clone_dir_platform(
    src: &Path,
    dest: &Path,
    dest_existed: bool,
    opts: &CloneOptions,
    deadline: Option<Instant>,
    cancel: Option<&CancellationToken>,
) -> Result<CloneOutcome, WorkspaceError> {
    if !dest_existed {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                WorkspaceError::CowFailed(format!(
                    "failed to create parent directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
        match macos_clonefile(src, dest) {
            Ok(()) => return Ok(CloneOutcome { used_cow: true }),
            Err(err) => {
                if opts.reflink_mode == ReflinkMode::Always {
                    return Err(WorkspaceError::CowFailed(format!(
                        "clonefile({} -> {}) failed: {err}",
                        src.display(),
                        dest.display()
                    )));
                }
                tracing::debug!(
                    error = %err,
                    src = %src.display(),
                    dest = %dest.display(),
                    "clonefile unavailable; falling back to recursive copy"
                );
                copy_dir_recursive_sync(src, dest, deadline, cancel)?;
                return Ok(CloneOutcome { used_cow: false });
            }
        }
    }

    // Destination already exists: merge top-level children via `clonefile(2)`.
    let mut used_cow = true;
    let mut merge_queue = vec![(src.to_path_buf(), dest.to_path_buf())];
    while let Some((cur_src, cur_dst)) = merge_queue.pop() {
        check_budget(deadline, cancel, "cow clone_dir")?;
        let entries = fs::read_dir(&cur_src).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to read source directory {}: {err}",
                cur_src.display()
            ))
        })?;
        for entry in entries {
            check_budget(deadline, cancel, "cow clone_dir")?;
            let entry = entry.map_err(|err| {
                WorkspaceError::CowFailed(format!(
                    "failed to read entry in {}: {err}",
                    cur_src.display()
                ))
            })?;
            let src_child = entry.path();
            let dst_child = cur_dst.join(entry.file_name());

            if path_exists_lstat(&dst_child) {
                let src_child_meta = fs::symlink_metadata(&src_child).map_err(|err| {
                    WorkspaceError::CowFailed(format!(
                        "failed to stat {}: {err}",
                        src_child.display()
                    ))
                })?;
                let dst_child_meta = fs::symlink_metadata(&dst_child).map_err(|err| {
                    WorkspaceError::CowFailed(format!(
                        "failed to stat {}: {err}",
                        dst_child.display()
                    ))
                })?;
                if !src_child_meta.file_type().is_symlink()
                    && src_child_meta.is_dir()
                    && !dst_child_meta.file_type().is_symlink()
                    && dst_child_meta.is_dir()
                {
                    merge_queue.push((src_child, dst_child));
                    continue;
                }
                remove_tree_sync(&dst_child).map_err(|err| {
                    WorkspaceError::CowFailed(format!(
                        "failed to replace existing destination {}: {err}",
                        dst_child.display()
                    ))
                })?;
            }

            match macos_clonefile(&src_child, &dst_child) {
                Ok(()) => {}
                Err(err) => {
                    if opts.reflink_mode == ReflinkMode::Always {
                        return Err(WorkspaceError::CowFailed(format!(
                            "clonefile({} -> {}) failed: {err}",
                            src_child.display(),
                            dst_child.display()
                        )));
                    }
                    used_cow = false;
                    copy_entry_recursive_sync(&src_child, &dst_child, deadline, cancel)?;
                }
            }
        }
    }

    Ok(CloneOutcome { used_cow })
}

#[cfg(target_os = "macos")]
fn macos_clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    /// `CLONE_NOFOLLOW` from `<sys/clonefile.h>` (do not follow symlinks).
    const CLONE_NOFOLLOW: u32 = 0x0001;

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;

    // SAFETY: Both pointers are valid NUL-terminated C strings for the duration of the syscall.
    let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn clone_dir_platform(
    src: &Path,
    dest: &Path,
    _dest_existed: bool,
    opts: &CloneOptions,
    deadline: Option<Instant>,
    cancel: Option<&CancellationToken>,
) -> Result<CloneOutcome, WorkspaceError> {
    let mut used_cow = true;
    let mut dir_mtimes: Vec<(PathBuf, SystemTime)> = Vec::new();
    let mut stack = vec![(src.to_path_buf(), dest.to_path_buf())];

    while let Some((cur_src, cur_dst)) = stack.pop() {
        check_budget(deadline, cancel, "cow clone_dir")?;

        let src_dir_meta = fs::symlink_metadata(&cur_src).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to stat source dir {}: {err}",
                cur_src.display()
            ))
        })?;
        fs::create_dir_all(&cur_dst).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to create directory {}: {err}",
                cur_dst.display()
            ))
        })?;
        let _ = fs::set_permissions(&cur_dst, src_dir_meta.permissions());
        if let Ok(mtime) = src_dir_meta.modified() {
            dir_mtimes.push((cur_dst.clone(), mtime));
        }

        let entries = fs::read_dir(&cur_src).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to read directory {}: {err}",
                cur_src.display()
            ))
        })?;
        for entry in entries {
            check_budget(deadline, cancel, "cow clone_dir")?;
            let entry = entry.map_err(|err| {
                WorkspaceError::CowFailed(format!(
                    "failed to iterate directory {}: {err}",
                    cur_src.display()
                ))
            })?;
            let src_child = entry.path();
            let dst_child = cur_dst.join(entry.file_name());
            let meta = fs::symlink_metadata(&src_child).map_err(|err| {
                WorkspaceError::CowFailed(format!("failed to lstat {}: {err}", src_child.display()))
            })?;

            if meta.file_type().is_symlink() {
                copy_symlink_sync(&src_child, &dst_child)?;
            } else if meta.is_dir() {
                stack.push((src_child, dst_child));
            } else if meta.is_file() {
                let file_cow =
                    linux_clone_regular_file(&src_child, &dst_child, &meta, opts.reflink_mode)?;
                if !file_cow {
                    used_cow = false;
                }
            } else {
                return Err(WorkspaceError::CowFailed(format!(
                    "unsupported special file in CoW source tree: {}",
                    src_child.display()
                )));
            }
        }
    }

    // Restore directory mtimes bottom-up after all child entries have been created.
    for (dir_path, mtime) in dir_mtimes.into_iter().rev() {
        set_path_mtime(&dir_path, mtime);
    }

    Ok(CloneOutcome { used_cow })
}

#[cfg(target_os = "linux")]
fn linux_clone_regular_file(
    src: &Path,
    dst: &Path,
    src_meta: &fs::Metadata,
    mode: ReflinkMode,
) -> Result<bool, WorkspaceError> {
    use std::os::fd::AsRawFd;

    if path_exists_lstat(dst) {
        remove_tree_sync(dst).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to remove existing destination file {}: {err}",
                dst.display()
            ))
        })?;
    }

    let mut src_file = File::open(src).map_err(|err| {
        WorkspaceError::CowFailed(format!("failed to open {}: {err}", src.display()))
    })?;
    let mut dst_file = File::create(dst).map_err(|err| {
        WorkspaceError::CowFailed(format!("failed to create {}: {err}", dst.display()))
    })?;

    // SAFETY: Both `dst_file` and `src_file` are open regular file descriptors and
    // `libc::FICLONE` takes a single `c_int` source file descriptor argument.
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), libc::FICLONE, src_file.as_raw_fd()) };
    let used_cow = if rc == 0 {
        true
    } else {
        let err = io::Error::last_os_error();
        if mode == ReflinkMode::Always {
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err(WorkspaceError::CowFailed(format!(
                "FICLONE ioctl({} -> {}) failed: {err}",
                src.display(),
                dst.display()
            )));
        }
        io::copy(&mut src_file, &mut dst_file).map_err(|copy_err| {
            WorkspaceError::CowFailed(format!(
                "fallback copy({} -> {}) failed: {copy_err}",
                src.display(),
                dst.display()
            ))
        })?;
        false
    };

    preserve_file_metadata(&dst_file, dst, src_meta)?;
    Ok(used_cow)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_dir_platform(
    src: &Path,
    dest: &Path,
    _dest_existed: bool,
    opts: &CloneOptions,
    deadline: Option<Instant>,
    cancel: Option<&CancellationToken>,
) -> Result<CloneOutcome, WorkspaceError> {
    if opts.reflink_mode == ReflinkMode::Always {
        return Err(WorkspaceError::CowFailed(
            "copy-on-write reflinks are not supported on this platform".to_owned(),
        ));
    }
    copy_dir_recursive_sync(src, dest, deadline, cancel)?;
    Ok(CloneOutcome { used_cow: false })
}

fn clone_file_sync(
    src: &Path,
    dest: &Path,
    opts: &CloneOptions,
) -> Result<CloneOutcome, WorkspaceError> {
    let deadline = opts.timeout.map(|d| Instant::now() + d);
    let cancel = opts.cancel.as_ref();
    check_budget(deadline, cancel, "cow clone_file")?;

    let src_meta = fs::symlink_metadata(src).map_err(|err| {
        WorkspaceError::CowFailed(format!(
            "source file {} is inaccessible: {err}",
            src.display()
        ))
    })?;
    if src_meta.file_type().is_symlink() || !src_meta.is_file() {
        return Err(WorkspaceError::CowFailed(format!(
            "source path {} is not a regular file",
            src.display()
        )));
    }

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to create parent directory {}: {err}",
                parent.display()
            ))
        })?;
    }

    #[cfg(target_os = "macos")]
    {
        if path_exists_lstat(dest) {
            remove_tree_sync(dest).map_err(|err| {
                WorkspaceError::CowFailed(format!(
                    "failed to remove existing destination file {}: {err}",
                    dest.display()
                ))
            })?;
        }
        match macos_clonefile(src, dest) {
            Ok(()) => Ok(CloneOutcome { used_cow: true }),
            Err(err) => {
                if opts.reflink_mode == ReflinkMode::Always {
                    return Err(WorkspaceError::CowFailed(format!(
                        "clonefile({} -> {}) failed: {err}",
                        src.display(),
                        dest.display()
                    )));
                }
                copy_regular_file_sync(src, dest, &src_meta)?;
                Ok(CloneOutcome { used_cow: false })
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let used_cow = linux_clone_regular_file(src, dest, &src_meta, opts.reflink_mode)?;
        Ok(CloneOutcome { used_cow })
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if opts.reflink_mode == ReflinkMode::Always {
            return Err(WorkspaceError::CowFailed(
                "copy-on-write reflinks are not supported on this platform".to_owned(),
            ));
        }
        copy_regular_file_sync(src, dest, &src_meta)?;
        Ok(CloneOutcome { used_cow: false })
    }
}

#[cfg(not(target_os = "linux"))]
fn copy_dir_recursive_sync(
    src: &Path,
    dest: &Path,
    deadline: Option<Instant>,
    cancel: Option<&CancellationToken>,
) -> Result<(), WorkspaceError> {
    let mut dir_mtimes: Vec<(PathBuf, SystemTime)> = Vec::new();
    let mut stack = vec![(src.to_path_buf(), dest.to_path_buf())];

    while let Some((cur_src, cur_dst)) = stack.pop() {
        check_budget(deadline, cancel, "cow copy_dir")?;
        let src_dir_meta = fs::symlink_metadata(&cur_src).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to stat source dir {}: {err}",
                cur_src.display()
            ))
        })?;
        fs::create_dir_all(&cur_dst).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to create directory {}: {err}",
                cur_dst.display()
            ))
        })?;
        let _ = fs::set_permissions(&cur_dst, src_dir_meta.permissions());
        if let Ok(mtime) = src_dir_meta.modified() {
            dir_mtimes.push((cur_dst.clone(), mtime));
        }

        let entries = fs::read_dir(&cur_src).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to read directory {}: {err}",
                cur_src.display()
            ))
        })?;
        for entry in entries {
            check_budget(deadline, cancel, "cow copy_dir")?;
            let entry = entry.map_err(|err| {
                WorkspaceError::CowFailed(format!(
                    "failed to iterate directory {}: {err}",
                    cur_src.display()
                ))
            })?;
            let src_child = entry.path();
            let dst_child = cur_dst.join(entry.file_name());
            let meta = fs::symlink_metadata(&src_child).map_err(|err| {
                WorkspaceError::CowFailed(format!("failed to lstat {}: {err}", src_child.display()))
            })?;

            if meta.file_type().is_symlink() {
                copy_symlink_sync(&src_child, &dst_child)?;
            } else if meta.is_dir() {
                stack.push((src_child, dst_child));
            } else if meta.is_file() {
                copy_regular_file_sync(&src_child, &dst_child, &meta)?;
            } else {
                return Err(WorkspaceError::CowFailed(format!(
                    "unsupported special file in copy source tree: {}",
                    src_child.display()
                )));
            }
        }
    }

    for (dir_path, mtime) in dir_mtimes.into_iter().rev() {
        set_path_mtime(&dir_path, mtime);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_entry_recursive_sync(
    src: &Path,
    dst: &Path,
    deadline: Option<Instant>,
    cancel: Option<&CancellationToken>,
) -> Result<(), WorkspaceError> {
    let meta = fs::symlink_metadata(src).map_err(|err| {
        WorkspaceError::CowFailed(format!("failed to lstat {}: {err}", src.display()))
    })?;
    if meta.file_type().is_symlink() {
        copy_symlink_sync(src, dst)
    } else if meta.is_dir() {
        copy_dir_recursive_sync(src, dst, deadline, cancel)
    } else if meta.is_file() {
        copy_regular_file_sync(src, dst, &meta)
    } else {
        Err(WorkspaceError::CowFailed(format!(
            "unsupported special file in copy source tree: {}",
            src.display()
        )))
    }
}

#[cfg(not(target_os = "linux"))]
fn copy_regular_file_sync(
    src: &Path,
    dst: &Path,
    src_meta: &fs::Metadata,
) -> Result<(), WorkspaceError> {
    if path_exists_lstat(dst) {
        remove_tree_sync(dst).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to remove existing destination file {}: {err}",
                dst.display()
            ))
        })?;
    }
    let mut src_file = File::open(src).map_err(|err| {
        WorkspaceError::CowFailed(format!("failed to open {}: {err}", src.display()))
    })?;
    let mut dst_file = File::create(dst).map_err(|err| {
        WorkspaceError::CowFailed(format!("failed to create {}: {err}", dst.display()))
    })?;
    io::copy(&mut src_file, &mut dst_file).map_err(|err| {
        WorkspaceError::CowFailed(format!(
            "failed to copy {} -> {}: {err}",
            src.display(),
            dst.display()
        ))
    })?;
    preserve_file_metadata(&dst_file, dst, src_meta)
}

fn preserve_file_metadata(
    dst_file: &File,
    dst_path: &Path,
    src_meta: &fs::Metadata,
) -> Result<(), WorkspaceError> {
    if let Ok(mtime) = src_meta.modified() {
        let _ = dst_file.set_times(FileTimes::new().set_modified(mtime));
    }
    // Apply permissions AFTER `set_times` in case source file is read-only (0o444).
    fs::set_permissions(dst_path, src_meta.permissions()).map_err(|err| {
        WorkspaceError::CowFailed(format!(
            "failed to preserve permissions on {}: {err}",
            dst_path.display()
        ))
    })
}

fn copy_symlink_sync(src: &Path, dst: &Path) -> Result<(), WorkspaceError> {
    let target = fs::read_link(src).map_err(|err| {
        WorkspaceError::CowFailed(format!("failed to read symlink {}: {err}", src.display()))
    })?;
    if path_exists_lstat(dst) {
        remove_tree_sync(dst).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to remove existing destination symlink {}: {err}",
                dst.display()
            ))
        })?;
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, dst).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to create symlink {} -> {}: {err}",
                dst.display(),
                target.display()
            ))
        })
    }

    #[cfg(windows)]
    {
        let target_is_dir = fs::metadata(src).is_ok_and(|m| m.is_dir());
        let res = if target_is_dir {
            std::os::windows::fs::symlink_dir(&target, dst)
        } else {
            std::os::windows::fs::symlink_file(&target, dst)
        };
        res.map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to create symlink {} -> {}: {err}",
                dst.display(),
                target.display()
            ))
        })
    }
}

#[cfg(unix)]
fn set_path_mtime(path: &Path, mtime: SystemTime) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::UNIX_EPOCH;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let (secs, nanos) = match mtime.duration_since(UNIX_EPOCH) {
        Ok(dur) => (
            i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
            i64::from(dur.subsec_nanos()),
        ),
        Err(err) => {
            let dur = err.duration();
            let secs = i64::try_from(dur.as_secs()).unwrap_or(0);
            let sub = i64::from(dur.subsec_nanos());
            if sub == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - sub)
            }
        }
    };
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: nanos,
        },
    ];
    // SAFETY: `c_path` is NUL-terminated and `times` points to a 2-element `timespec` array.
    unsafe {
        let _ = libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        );
    }
}

#[cfg(not(unix))]
fn set_path_mtime(_path: &Path, _mtime: SystemTime) {
    // Directory mtimes on Windows are best-effort; regular file mtimes are preserved via `File::set_times`.
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        canonical_path(&dir)
    }

    #[tokio::test]
    async fn clone_dir_copies_tree_merges_existing_and_preserves_symlinks() {
        let root = make_temp_dir("cadre-cow-dir");
        let src = root.join("src");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("hello.txt"), b"hello cow\n").unwrap();
        fs::write(src.join("nested/data.bin"), b"binary-payload").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(src.join("run.sh"), b"#!/bin/sh\necho ok\n").unwrap();
            fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("hello.txt", src.join("link.txt")).unwrap();
        }

        // Fresh destination (single-syscall clonefile on macOS)
        let dest_fresh = root.join("dest-fresh");
        let outcome = CowFs::clone_dir(&src, &dest_fresh, &CloneOptions::default())
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(dest_fresh.join("hello.txt")).unwrap(),
            "hello cow\n"
        );
        assert_eq!(
            fs::read(dest_fresh.join("nested/data.bin")).unwrap(),
            b"binary-payload"
        );
        #[cfg(target_os = "macos")]
        assert!(
            outcome.used_cow,
            "APFS macOS temp dir should use clonefile(2)"
        );
        #[cfg(not(target_os = "macos"))]
        let _ = outcome;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let link_meta = fs::symlink_metadata(dest_fresh.join("link.txt")).unwrap();
            assert!(link_meta.file_type().is_symlink());
            assert_eq!(
                fs::read_link(dest_fresh.join("link.txt")).unwrap(),
                PathBuf::from("hello.txt")
            );
            let mode = fs::metadata(dest_fresh.join("run.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o100, 0, "executable bit should be preserved");
        }

        // Existing destination merges entries while keeping unrelated preexisting files
        let dest_merge = root.join("dest-merge");
        fs::create_dir_all(&dest_merge).unwrap();
        fs::write(dest_merge.join("preexisting.txt"), b"keep-me").unwrap();

        CowFs::clone_dir(&src, &dest_merge, &CloneOptions::default())
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(dest_merge.join("preexisting.txt")).unwrap(),
            "keep-me"
        );
        assert_eq!(
            fs::read_to_string(dest_merge.join("hello.txt")).unwrap(),
            "hello cow\n"
        );

        // Mutating cloned file does NOT affect source (true copy-on-write isolation)
        fs::write(dest_fresh.join("hello.txt"), b"mutated\n").unwrap();
        assert_eq!(
            fs::read_to_string(src.join("hello.txt")).unwrap(),
            "hello cow\n"
        );

        let _ = remove_tree_sync(&root);
    }

    #[tokio::test]
    async fn clone_dir_rejects_missing_or_file_src_and_honors_cancellation() {
        let root = make_temp_dir("cadre-cow-err");
        let regular_file = root.join("file.txt");
        fs::write(&regular_file, b"hi").unwrap();

        let err_missing = CowFs::clone_dir(
            &root.join("missing"),
            &root.join("out"),
            &CloneOptions::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(err_missing.code(), "WORKSPACE_COW_FAILED");
        assert!(!root.join("out").exists());

        let err_file =
            CowFs::clone_dir(&regular_file, &root.join("out2"), &CloneOptions::default())
                .await
                .unwrap_err();
        assert_eq!(err_file.code(), "WORKSPACE_COW_FAILED");
        assert!(!root.join("out2").exists());

        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"a").unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel();
        let err_cancel = CowFs::clone_dir(
            &src,
            &root.join("out-cancelled"),
            &CloneOptions {
                reflink_mode: ReflinkMode::Auto,
                timeout: Some(Duration::from_secs(5)),
                cancel: Some(cancel),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err_cancel.code(), "WORKSPACE_CANCELLED");
        assert!(!root.join("out-cancelled").exists());

        let _ = remove_tree_sync(&root);
    }

    #[tokio::test]
    async fn clone_file_works_and_reflink_always_behaves_per_platform() {
        let root = make_temp_dir("cadre-cow-file");
        let src = root.join("a.bin");
        let dst = root.join("b.bin");
        fs::write(&src, b"cow file contents").unwrap();

        let res = CowFs::clone_file(
            &src,
            &dst,
            &CloneOptions {
                reflink_mode: ReflinkMode::Always,
                ..CloneOptions::default()
            },
        )
        .await;

        #[cfg(target_os = "macos")]
        {
            let outcome = res.expect("clonefile should succeed on APFS");
            assert!(outcome.used_cow);
            assert_eq!(fs::read(&dst).unwrap(), b"cow file contents");
        }
        #[cfg(windows)]
        {
            let err = res.unwrap_err();
            assert_eq!(err.code(), "WORKSPACE_COW_FAILED");
        }
        #[cfg(target_os = "linux")]
        {
            // On Linux, `ReflinkMode::Always` succeeds on btrfs/xfs or returns `WORKSPACE_COW_FAILED` on ext4/tmpfs.
            match res {
                Ok(outcome) => {
                    assert!(outcome.used_cow);
                    assert_eq!(fs::read(&dst).unwrap(), b"cow file contents");
                }
                Err(err) => assert_eq!(err.code(), "WORKSPACE_COW_FAILED"),
            }
        }

        let _ = remove_tree_sync(&root);
    }

    #[test]
    fn make_tree_removable_unlocks_readonly_files_and_dirs() {
        let root = make_temp_dir("cadre-removable");
        let ro_file = root.join("ro-single.txt");
        fs::write(&ro_file, b"locked").unwrap();

        let ro_tree = root.join("ro-tree");
        let inner = ro_tree.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let inner_file = inner.join("f.txt");
        fs::write(&inner_file, b"x").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
            fs::set_permissions(&inner_file, fs::Permissions::from_mode(0o444)).unwrap();
            fs::set_permissions(&inner, fs::Permissions::from_mode(0o555)).unwrap();
        }
        #[cfg(not(unix))]
        {
            let mut perms = fs::metadata(&ro_file).unwrap().permissions();
            perms.set_readonly(true);
            fs::set_permissions(&ro_file, perms).unwrap();

            let mut perms2 = fs::metadata(&inner_file).unwrap().permissions();
            perms2.set_readonly(true);
            fs::set_permissions(&inner_file, perms2).unwrap();
        }

        make_tree_removable(&ro_file);
        fs::write(&ro_file, b"unlocked").unwrap();

        make_tree_removable(&ro_tree);
        fs::remove_dir_all(&ro_tree).unwrap();
        assert!(!ro_tree.exists());

        assert!(assert_canonical_real_dir(&root));
        assert!(!assert_canonical_real_dir(&ro_file));
        assert!(!assert_canonical_real_dir(&root.join("missing")));

        let _ = remove_tree_sync(&root);
    }
}
