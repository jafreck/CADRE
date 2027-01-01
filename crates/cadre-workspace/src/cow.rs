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
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{CancellationToken, WorkspaceError};
use crate::lock::{AsyncFileLock, LockOptions};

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

/// Resolve `path` by canonicalizing its deepest existing ancestor (stripping
/// Windows verbatim prefixes) and appending any non-existent trailing segments.
pub(crate) fn canonicalize_deepest_ancestor(path: &Path) -> PathBuf {
    let normalized = normalize_lexical(path);
    let mut cursor: &Path = &normalized;
    let mut missing_tail: Vec<OsString> = Vec::new();

    loop {
        if let Ok(canon) = fs::canonicalize(cursor).map(strip_verbatim_prefix) {
            let mut full = canon;
            for segment in missing_tail.into_iter().rev() {
                full.push(segment);
            }
            return full;
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) if parent != cursor => {
                missing_tail.push(name.to_os_string());
                cursor = parent;
            }
            _ => return normalized,
        }
    }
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
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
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
        if !meta.file_type().is_symlink() {
            make_file_writable(path, &meta);
        }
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
    // Canonicalize `src` after verifying it resolves to a directory so a top-level
    // symlinked source root is followed consistently across macOS (`clonefile(CLONE_NOFOLLOW)`),
    // Linux, and Windows while still preserving symlinks *inside* `src`.
    let src = fs::canonicalize(src)
        .map(strip_verbatim_prefix)
        .map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to canonicalize source directory {}: {err}",
                src.display()
            ))
        })?;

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

    let result = clone_dir_platform(&src, dest, dest_existed, opts, deadline, cancel);
    if result.is_err() && !dest_existed {
        let _ = remove_tree_sync(dest);
    }
    result
}

fn ensure_real_dir_for_clone(cur_dst: &Path) -> Result<(), WorkspaceError> {
    match fs::symlink_metadata(cur_dst) {
        Ok(dst_meta) => {
            if dst_meta.file_type().is_symlink() || !dst_meta.is_dir() {
                remove_tree_sync(cur_dst).map_err(|err| {
                    WorkspaceError::CowFailed(format!(
                        "failed to replace existing destination {}: {err}",
                        cur_dst.display()
                    ))
                })?;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(WorkspaceError::CowFailed(format!(
                "failed to stat destination {}: {err}",
                cur_dst.display()
            )));
        }
    }
    fs::create_dir_all(cur_dst).map_err(|err| {
        WorkspaceError::CowFailed(format!(
            "failed to create directory {}: {err}",
            cur_dst.display()
        ))
    })
}

fn restore_dir_metadata_bottom_up(dir_meta: Vec<(PathBuf, Option<SystemTime>, fs::Permissions)>) {
    // Restore mtimes before permissions bottom-up so read-only directories (e.g. `0o555`)
    // never block child creation or mtime updates on descendants.
    for (dir_path, mtime, perms) in dir_meta.into_iter().rev() {
        if let Some(mtime) = mtime {
            set_path_mtime(&dir_path, mtime);
        }
        let _ = fs::set_permissions(&dir_path, perms);
    }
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
    let mut dir_meta: Vec<(PathBuf, Option<SystemTime>, fs::Permissions)> = Vec::new();
    let mut stack = vec![(src.to_path_buf(), dest.to_path_buf())];

    while let Some((cur_src, cur_dst)) = stack.pop() {
        check_budget(deadline, cancel, "cow clone_dir")?;

        let src_dir_meta = fs::symlink_metadata(&cur_src).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to stat source dir {}: {err}",
                cur_src.display()
            ))
        })?;
        ensure_real_dir_for_clone(&cur_dst)?;
        dir_meta.push((
            cur_dst.clone(),
            src_dir_meta.modified().ok(),
            src_dir_meta.permissions(),
        ));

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

    restore_dir_metadata_bottom_up(dir_meta);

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
    let mut dir_meta: Vec<(PathBuf, Option<SystemTime>, fs::Permissions)> = Vec::new();
    let mut stack = vec![(src.to_path_buf(), dest.to_path_buf())];

    while let Some((cur_src, cur_dst)) = stack.pop() {
        check_budget(deadline, cancel, "cow copy_dir")?;
        let src_dir_meta = fs::symlink_metadata(&cur_src).map_err(|err| {
            WorkspaceError::CowFailed(format!(
                "failed to stat source dir {}: {err}",
                cur_src.display()
            ))
        })?;
        ensure_real_dir_for_clone(&cur_dst)?;
        dir_meta.push((
            cur_dst.clone(),
            src_dir_meta.modified().ok(),
            src_dir_meta.permissions(),
        ));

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

    restore_dir_metadata_bottom_up(dir_meta);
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
        use std::os::windows::fs::FileTypeExt;
        let target_is_dir = fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_symlink_dir())
            || fs::metadata(src).is_ok_and(|m| m.is_dir());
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
            libc::time_t::try_from(dur.as_secs()).unwrap_or(libc::time_t::MAX),
            libc::c_long::from(i32::try_from(dur.subsec_nanos()).unwrap_or(0)),
        ),
        Err(err) => {
            let dur = err.duration();
            let secs = libc::time_t::try_from(dur.as_secs()).unwrap_or(0);
            let sub = libc::c_long::from(i32::try_from(dur.subsec_nanos()).unwrap_or(0));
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

// ============================================================================
// Seed security, hashing, and content-addressed OS-locked `SeedCache`
// ============================================================================

/// Inputs hashed deterministically to compute a content-addressed seed cache key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheKeyInput {
    /// Toolchain identifier (e.g., `"node-26"`, `"rustc-1.88.0"`).
    pub toolchain_version: String,
    /// Map of relative lockfile path -> SHA-256 hex content digest (sorted via `BTreeMap`).
    pub lockfile_hashes: BTreeMap<String, String>,
    /// Build profile identifier (e.g., `"debug"`, `"release"`).
    pub build_profile: String,
}

/// Options controlling [`SeedCache::promote_from`].
#[derive(Debug, Clone, Default)]
pub struct SeedPromoteOptions {
    /// Relative paths stripped from the staged seed tree before atomic promotion.
    pub strip_paths: Vec<String>,
    /// Skip [`sanitize_cloned_seed_tree`] (used internally for commit seeds that may
    /// legitimately contain repository symlinks).
    pub skip_sanitize: bool,
    /// Options passed to [`CowFs::clone_dir`].
    pub clone_options: CloneOptions,
    /// Optional lock timeout / cancellation configuration.
    pub lock_options: LockOptions,
}

/// Options controlling [`SeedCache::seed_to`].
#[derive(Debug, Clone, Default)]
pub struct SeedApplyOptions {
    /// Relative paths stripped from the destination tree after cloning.
    pub strip_paths: Vec<String>,
    /// Skip [`has_disallowed_seed_entries`] validation before cloning.
    pub skip_validation: bool,
    /// Options passed to [`CowFs::clone_dir`].
    pub clone_options: CloneOptions,
    /// Optional lock timeout / cancellation configuration.
    pub lock_options: LockOptions,
}

/// Validate a single path segment (`namespace`, `key`, `lease_id`, etc.) against
/// directory traversal, separators, and NUL bytes.
pub(crate) fn validate_path_segment(segment: &str, label: &str) -> Result<(), WorkspaceError> {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.contains("..")
        || segment.contains('/')
        || segment.contains('\\')
        || segment.contains('\0')
    {
        return Err(WorkspaceError::SeedUnsafe(format!(
            "invalid {label} segment: {segment:?}"
        )));
    }
    Ok(())
}

/// Validate that `rel_path` is strictly relative and stays strictly inside `root_dir`.
pub(crate) fn resolve_relative_within_root(
    root_dir: &Path,
    rel_path: &str,
    label: &str,
) -> Result<PathBuf, WorkspaceError> {
    if rel_path.is_empty()
        || rel_path.contains('\0')
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || Path::new(rel_path).is_absolute()
        || (rel_path.len() >= 2
            && rel_path.as_bytes()[0].is_ascii_alphabetic()
            && rel_path.as_bytes()[1] == b':')
    {
        return Err(WorkspaceError::SeedUnsafe(format!(
            "invalid {label} path (must be relative within root): {rel_path:?}"
        )));
    }

    let normalized_root = normalize_lexical(root_dir);
    let mut candidate = normalized_root.clone();
    for segment in rel_path.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                if !candidate.pop() || !candidate.starts_with(&normalized_root) {
                    return Err(WorkspaceError::SeedUnsafe(format!(
                        "invalid {label} path (escapes root): {rel_path:?}"
                    )));
                }
            }
            part => candidate.push(part),
        }
    }

    if candidate == normalized_root || !candidate.starts_with(&normalized_root) {
        return Err(WorkspaceError::SeedUnsafe(format!(
            "invalid {label} path (escapes root): {rel_path:?}"
        )));
    }
    Ok(candidate)
}

/// Compute the deterministic SHA-256 hex seed cache key matching `@cadre-dev/workspace` semantics.
///
/// Serializes `{"toolchainVersion":...,"lockfileHashes":{...sorted...},"buildProfile":...}`
/// and returns its lowercase hex SHA-256 digest.
pub fn compute_cache_seed_key(input: &CacheKeyInput) -> String {
    let payload = serde_json::to_string(input).expect("CacheKeyInput serialization is infallible");
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    hex::encode(hasher.finalize())
}

fn path_is_strictly_within(child: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let child_parts: Vec<String> = child
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let root_parts: Vec<String> = root
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        child_parts.len() > root_parts.len() && child_parts.starts_with(&root_parts)
    }
    #[cfg(not(windows))]
    {
        child != root && child.starts_with(root)
    }
}

fn path_is_within_or_eq(child: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let child_parts: Vec<String> = child
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let root_parts: Vec<String> = root
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        child_parts.starts_with(&root_parts)
    }
    #[cfg(not(windows))]
    {
        child.starts_with(root)
    }
}

/// Hash a list of relative lockfile paths inside `worktree_dir` with SHA-256.
///
/// Missing files are omitted; paths escaping `worktree_dir` (lexically or via
/// symlinks) or absolute paths return [`WorkspaceError::SeedUnsafe`].
#[tracing::instrument(
    name = "workspace.seed.hash_lockfiles",
    level = "debug",
    skip(lockfiles),
    fields(worktree_dir = %worktree_dir.display(), count = lockfiles.len())
)]
pub async fn hash_lockfiles(
    worktree_dir: &Path,
    lockfiles: &[&str],
) -> Result<BTreeMap<String, String>, WorkspaceError> {
    let base_dir = normalize_lexical(worktree_dir);
    let paths: Vec<(String, PathBuf)> = lockfiles
        .iter()
        .map(|rel| {
            let full = resolve_relative_within_root(&base_dir, rel, "lockfile")?;
            Ok(((*rel).to_owned(), full))
        })
        .collect::<Result<Vec<_>, WorkspaceError>>()?;

    tokio::task::spawn_blocking(move || {
        let canon_root = match fs::canonicalize(&base_dir).map(strip_verbatim_prefix) {
            Ok(root) => root,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(BTreeMap::new());
            }
            Err(err) => {
                return Err(WorkspaceError::io(
                    format!(
                        "failed to canonicalize worktree root {}",
                        base_dir.display()
                    ),
                    &err,
                ));
            }
        };

        let mut result = BTreeMap::new();
        for (rel, full) in paths {
            match fs::canonicalize(&full).map(strip_verbatim_prefix) {
                Ok(canon_full) => {
                    if !path_is_strictly_within(&canon_full, &canon_root) {
                        return Err(WorkspaceError::SeedUnsafe(format!(
                            "lockfile {rel:?} resolves outside worktree root"
                        )));
                    }
                    let bytes = fs::read(&canon_full).map_err(|err| {
                        WorkspaceError::io(
                            format!("failed to read lockfile {}", canon_full.display()),
                            &err,
                        )
                    })?;
                    let mut hasher = Sha256::new();
                    hasher.update(&bytes);
                    result.insert(rel, hex::encode(hasher.finalize()));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    let mut cursor = full.parent();
                    while let Some(ancestor) = cursor {
                        match fs::canonicalize(ancestor).map(strip_verbatim_prefix) {
                            Ok(canon_ancestor) => {
                                if !path_is_within_or_eq(&canon_ancestor, &canon_root) {
                                    return Err(WorkspaceError::SeedUnsafe(format!(
                                        "lockfile {rel:?} traverses symlink outside worktree root"
                                    )));
                                }
                                break;
                            }
                            Err(anc_err)
                                if matches!(
                                    anc_err.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                                ) =>
                            {
                                cursor = ancestor.parent();
                            }
                            Err(anc_err) => {
                                return Err(WorkspaceError::io(
                                    format!(
                                        "failed to inspect lockfile ancestor {}",
                                        ancestor.display()
                                    ),
                                    &anc_err,
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    return Err(WorkspaceError::io(
                        format!("failed to inspect lockfile {}", full.display()),
                        &err,
                    ));
                }
            }
        }
        Ok(result)
    })
    .await
    .map_err(|err| WorkspaceError::IoError(format!("hash_lockfiles task failed: {err}")))?
}

/// Validate and normalize permissions on a freshly cloned build-cache seed tree.
///
/// Rejects (with [`WorkspaceError::SeedUnsafe`]):
/// - symlink or non-directory roots
/// - any symbolic link (including relative, absolute, dangling, or escaping symlinks)
/// - any `.git` directory or marker entry inside the seed tree
/// - hardlinks (`nlink > 1` on Unix)
/// - setuid/setgid/sticky mode bits (`mode & 0o7000 != 0` on Unix)
/// - non-regular/non-directory special entries (FIFOs, sockets, devices)
///
/// Normalizes permissions on Unix: directories to `0o700`, executable files to `0o700`,
/// non-executable files to `0o600`.
pub fn sanitize_cloned_seed_tree(root: &Path) -> Result<(), WorkspaceError> {
    let root_meta = fs::symlink_metadata(root).map_err(|err| {
        WorkspaceError::SeedUnsafe(format!(
            "cannot inspect seed root {}: {err}",
            root.display()
        ))
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(WorkspaceError::SeedUnsafe(format!(
            "seed root {} is not a real directory",
            root.display()
        )));
    }
    sanitize_seed_dir_perms(root, &root_meta)?;

    let mut stack = vec![root.to_path_buf()];
    while let Some(current_dir) = stack.pop() {
        let entries = fs::read_dir(&current_dir).map_err(|err| {
            WorkspaceError::SeedUnsafe(format!(
                "failed to read seed directory {}: {err}",
                current_dir.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                WorkspaceError::SeedUnsafe(format!(
                    "failed to iterate seed directory {}: {err}",
                    current_dir.display()
                ))
            })?;
            if let Some(child_dir) = sanitize_seed_entry(&entry)? {
                stack.push(child_dir);
            }
        }
    }

    Ok(())
}

fn sanitize_seed_dir_perms(path: &Path, meta: &fs::Metadata) -> Result<(), WorkspaceError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o7000) != 0 {
            return Err(WorkspaceError::SeedUnsafe(format!(
                "disallowed special mode bits on {}",
                path.display()
            )));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|err| {
            WorkspaceError::SeedUnsafe(format!(
                "failed to chmod seed dir {}: {err}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    let _ = (path, meta);
    Ok(())
}

fn is_dot_git_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
}

fn sanitize_seed_entry(entry: &fs::DirEntry) -> Result<Option<PathBuf>, WorkspaceError> {
    let entry_path = entry.path();
    if is_dot_git_name(&entry.file_name()) {
        return Err(WorkspaceError::SeedUnsafe(format!(
            "disallowed .git entry in seed tree: {}",
            entry_path.display()
        )));
    }

    let meta = fs::symlink_metadata(&entry_path).map_err(|err| {
        WorkspaceError::SeedUnsafe(format!(
            "failed to lstat seed entry {}: {err}",
            entry_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(WorkspaceError::SeedUnsafe(format!(
            "disallowed symlink in seed tree: {}",
            entry_path.display()
        )));
    }

    if meta.is_dir() {
        sanitize_seed_dir_perms(&entry_path, &meta)?;
        Ok(Some(entry_path))
    } else if meta.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let mode = meta.permissions().mode();
            if (mode & 0o7000) != 0 {
                return Err(WorkspaceError::SeedUnsafe(format!(
                    "disallowed special mode bits on {}",
                    entry_path.display()
                )));
            }
            if meta.nlink() > 1 {
                return Err(WorkspaceError::SeedUnsafe(format!(
                    "disallowed hardlink (nlink={}) in seed tree: {}",
                    meta.nlink(),
                    entry_path.display()
                )));
            }
            let new_mode = if (mode & 0o100) != 0 { 0o700 } else { 0o600 };
            fs::set_permissions(&entry_path, fs::Permissions::from_mode(new_mode)).map_err(
                |err| {
                    WorkspaceError::SeedUnsafe(format!(
                        "failed to chmod seed file {}: {err}",
                        entry_path.display()
                    ))
                },
            )?;
        }
        Ok(None)
    } else {
        Err(WorkspaceError::SeedUnsafe(format!(
            "disallowed special entry in seed tree: {}",
            entry_path.display()
        )))
    }
}

/// Read-only inspection checking whether `root` contains any entry disallowed in a
/// build-cache seed (symlinks, `.git`, hardlinks, special files, setuid/setgid/sticky
/// bits, non-owner-rwx directories on Unix, or missing/unreadable paths).
pub fn has_disallowed_seed_entries(root: &Path) -> bool {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return true;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = root_meta.permissions().mode();
        if (mode & 0o7000) != 0 || (mode & 0o700) != 0o700 {
            return true;
        }
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(current_dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current_dir) else {
            return true;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            if is_dot_git_name(&entry.file_name()) {
                return true;
            }
            let entry_path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                return true;
            };
            if meta.file_type().is_symlink() {
                return true;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if (meta.permissions().mode() & 0o7000) != 0 {
                    return true;
                }
            }
            if meta.is_dir() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o700) != 0o700 {
                        return true;
                    }
                }
                stack.push(entry_path);
            } else if meta.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() > 1 {
                        return true;
                    }
                }
            } else {
                return true;
            }
        }
    }

    false
}

fn strip_confined_paths_sync(
    root_dir: &Path,
    strip_paths: &[String],
) -> Result<(), WorkspaceError> {
    if strip_paths.is_empty() {
        return Ok(());
    }
    let real_root = fs::canonicalize(root_dir)
        .map(strip_verbatim_prefix)
        .map_err(|err| {
            WorkspaceError::IoError(format!(
                "failed to canonicalize {}: {err}",
                root_dir.display()
            ))
        })?;

    for rel_path in strip_paths {
        let candidate = resolve_relative_within_root(&real_root, rel_path, "stripPath")?;
        let rel = candidate.strip_prefix(&real_root).map_err(|_| {
            WorkspaceError::SeedUnsafe(format!("invalid stripPath (escapes root): {rel_path:?}"))
        })?;
        let parts: Vec<OsString> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(p) => Some(p.to_os_string()),
                _ => None,
            })
            .collect();

        let mut current = real_root.clone();
        let mut skip_entry = false;
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(WorkspaceError::SeedUnsafe(format!(
                            "stripPath traverses non-directory or symlink ancestor: {rel_path:?}"
                        )));
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    skip_entry = true;
                    break;
                }
                Err(err) => {
                    return Err(WorkspaceError::io(
                        format!("failed to lstat ancestor {}", current.display()),
                        &err,
                    ));
                }
            }
        }
        if skip_entry {
            continue;
        }

        match fs::symlink_metadata(&candidate) {
            Ok(_) => {
                remove_tree_sync(&candidate).map_err(|err| {
                    WorkspaceError::io(
                        format!("failed to strip path {}", candidate.display()),
                        &err,
                    )
                })?;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => {
                return Err(WorkspaceError::io(
                    format!("failed to inspect strip target {}", candidate.display()),
                    &err,
                ));
            }
        }
    }

    Ok(())
}

fn dir_is_non_empty(dir: &Path) -> bool {
    fs::read_dir(dir)
        .ok()
        .and_then(|mut iter| iter.next())
        .is_some()
}

fn snapshot_dir_entries(dir: &Path) -> Result<HashSet<OsString>, WorkspaceError> {
    let entries = fs::read_dir(dir).map_err(|err| {
        WorkspaceError::io(format!("failed to read directory {}", dir.display()), &err)
    })?;
    let mut set = HashSet::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            WorkspaceError::io(
                format!("failed to iterate directory {}", dir.display()),
                &err,
            )
        })?;
        set.insert(entry.file_name());
    }
    Ok(set)
}

fn clean_created_children_sync(dest_dir: &Path, pre_existing: &HashSet<OsString>) {
    let Ok(entries) = fs::read_dir(dest_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !pre_existing.contains(&entry.file_name()) {
            let _ = remove_tree_sync(&entry.path());
        }
    }
}

/// Content-addressed immutable Copy-on-Write seed cache guarded by per-key cross-process OS locks.
#[derive(Debug, Clone)]
pub struct SeedCache {
    root_dir: PathBuf,
    locks_dir: PathBuf,
}

impl SeedCache {
    /// Create a seed cache rooted at `root_dir`, storing OS lockfiles under `<root_dir>/.locks`.
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        let root_dir = normalize_lexical(&root_dir.into());
        let locks_dir = root_dir.join(".locks");
        Self {
            root_dir,
            locks_dir,
        }
    }

    /// Create a seed cache rooted at `root_dir` with OS lockfiles stored under `locks_dir`
    /// (e.g., `<state_dir>/locks`).
    pub fn with_locks_dir(root_dir: impl Into<PathBuf>, locks_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: normalize_lexical(&root_dir.into()),
            locks_dir: normalize_lexical(&locks_dir.into()),
        }
    }

    /// Root directory of this seed store.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Lockfile directory used to serialize concurrent promotions and applications.
    pub fn locks_dir(&self) -> &Path {
        &self.locks_dir
    }

    fn key_lock(&self, namespace: &str, key: &str) -> AsyncFileLock {
        AsyncFileLock::for_key(&self.locks_dir, &format!("seed:{namespace}"), key)
    }

    /// Compute and validate the canonical target path `<root_dir>/<namespace>/<key>`.
    pub fn get_seed_path(&self, namespace: &str, key: &str) -> Result<PathBuf, WorkspaceError> {
        validate_path_segment(namespace, "namespace")?;
        validate_path_segment(key, "key")?;
        let seed_path = normalize_lexical(&self.root_dir.join(namespace).join(key));
        if seed_path == self.root_dir || !seed_path.starts_with(&self.root_dir) {
            return Err(WorkspaceError::SeedUnsafe(format!(
                "seed path escapes cache root: {namespace}/{key}"
            )));
        }
        Ok(seed_path)
    }

    /// Returns `true` iff a non-empty canonical seed directory exists for `(namespace, key)`.
    pub async fn has_seed(&self, namespace: &str, key: &str) -> Result<bool, WorkspaceError> {
        let seed_path = self.get_seed_path(namespace, key)?;
        tokio::task::spawn_blocking(move || {
            assert_canonical_real_dir(&seed_path) && dir_is_non_empty(&seed_path)
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("has_seed task failed: {err}")))
    }

    /// Atomically promote `source_dir` into the immutable seed cache under `(namespace, key)`.
    ///
    /// Acquires a per-key cross-process OS lock, clones `source_dir` into a unique temp staging
    /// directory, sanitizes the staged tree (unless `opts.skip_sanitize`), strips any
    /// `opts.strip_paths`, and atomically swaps the staged tree into place.
    ///
    /// Returns `Ok(false)` if `source_dir` does not exist, is not a canonical real directory,
    /// or is empty.
    #[tracing::instrument(
        name = "workspace.seed.promote_from",
        level = "debug",
        skip(self, opts),
        fields(namespace = %namespace, key = %key, source_dir = %source_dir.display())
    )]
    pub async fn promote_from(
        &self,
        namespace: &str,
        key: &str,
        source_dir: &Path,
        opts: &SeedPromoteOptions,
    ) -> Result<bool, WorkspaceError> {
        let seed_path = self.get_seed_path(namespace, key)?;
        let _guard = self
            .key_lock(namespace, key)
            .acquire_with_options(&opts.lock_options)
            .await?;

        let resolved_source = normalize_lexical(source_dir);
        let source_valid = tokio::task::spawn_blocking({
            let src = resolved_source.clone();
            move || assert_canonical_real_dir(&src) && dir_is_non_empty(&src)
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("promote_from check failed: {err}")))?;
        if !source_valid {
            return Ok(false);
        }

        let namespace_dir = seed_path
            .parent()
            .ok_or_else(|| WorkspaceError::SeedUnsafe("seed path has no parent".to_owned()))?
            .to_path_buf();

        let ns_ready = tokio::task::spawn_blocking({
            let ns_dir = namespace_dir.clone();
            move || -> Result<bool, WorkspaceError> {
                fs::create_dir_all(&ns_dir).map_err(|err| {
                    WorkspaceError::io(
                        format!("failed to create seed namespace dir {}", ns_dir.display()),
                        &err,
                    )
                })?;
                Ok(assert_canonical_real_dir(&ns_dir))
            }
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("namespace setup task failed: {err}")))??;
        if !ns_ready {
            return Ok(false);
        }

        let tmp_dir = namespace_dir.join(format!("{key}.tmp-{}", Uuid::new_v4()));

        // Clone source_dir -> tmp_dir via CowFs.
        if let Err(err) = CowFs::clone_dir(&resolved_source, &tmp_dir, &opts.clone_options).await {
            let cleanup = tmp_dir.clone();
            let _ = tokio::task::spawn_blocking(move || remove_tree_sync(&cleanup)).await;
            return Err(err);
        }

        let skip_sanitize = opts.skip_sanitize;
        let strip_paths = opts.strip_paths.clone();
        let key_owned = key.to_owned();

        tokio::task::spawn_blocking(move || -> Result<bool, WorkspaceError> {
            let inner = (|| -> Result<bool, WorkspaceError> {
                if !skip_sanitize {
                    sanitize_cloned_seed_tree(&tmp_dir)?;
                }
                strip_confined_paths_sync(&tmp_dir, &strip_paths)?;

                let old_dir = if path_exists_lstat(&seed_path) {
                    let old = namespace_dir.join(format!("{key_owned}.old-{}", Uuid::new_v4()));
                    fs::rename(&seed_path, &old).map_err(|err| {
                        WorkspaceError::io(
                            format!(
                                "failed to rotate existing seed {} -> {}",
                                seed_path.display(),
                                old.display()
                            ),
                            &err,
                        )
                    })?;
                    Some(old)
                } else {
                    None
                };

                if let Err(err) = fs::rename(&tmp_dir, &seed_path) {
                    if let Some(ref old) = old_dir {
                        let _ = fs::rename(old, &seed_path);
                    }
                    return Err(WorkspaceError::io(
                        format!(
                            "failed to promote staged seed {} -> {}",
                            tmp_dir.display(),
                            seed_path.display()
                        ),
                        &err,
                    ));
                }

                if let Some(old) = old_dir {
                    let _ = remove_tree_sync(&old);
                }
                Ok(true)
            })();

            if inner.is_err() {
                let _ = remove_tree_sync(&tmp_dir);
            }
            inner
        })
        .await
        .map_err(|err| {
            WorkspaceError::IoError(format!("promote_from finalize task failed: {err}"))
        })?
    }

    /// Hydrate `dest_dir` from the cached seed `(namespace, key)` via [`CowFs::clone_dir`].
    ///
    /// Acquires a per-key cross-process OS lock, validates the seed tree (unless
    /// `opts.skip_validation`), clones into `dest_dir` while preserving unrelated
    /// pre-existing files, and strips `opts.strip_paths` (rolling back newly created
    /// children on any error).
    ///
    /// Returns `Ok(false)` if the seed does not exist, is empty, or `dest_dir` is not
    /// a canonical real directory.
    #[tracing::instrument(
        name = "workspace.seed.seed_to",
        level = "debug",
        skip(self, opts),
        fields(namespace = %namespace, key = %key, dest_dir = %dest_dir.display())
    )]
    pub async fn seed_to(
        &self,
        namespace: &str,
        key: &str,
        dest_dir: &Path,
        opts: &SeedApplyOptions,
    ) -> Result<bool, WorkspaceError> {
        let seed_path = self.get_seed_path(namespace, key)?;
        let _guard = self
            .key_lock(namespace, key)
            .acquire_with_options(&opts.lock_options)
            .await?;

        let resolved_dest = normalize_lexical(dest_dir);
        let skip_validation = opts.skip_validation;

        let pre_existing = tokio::task::spawn_blocking({
            let seed = seed_path.clone();
            let dest = resolved_dest.clone();
            move || -> Result<Option<HashSet<OsString>>, WorkspaceError> {
                if !assert_canonical_real_dir(&seed) || !assert_canonical_real_dir(&dest) {
                    return Ok(None);
                }
                if !dir_is_non_empty(&seed) {
                    return Ok(None);
                }
                if !skip_validation && has_disallowed_seed_entries(&seed) {
                    return Err(WorkspaceError::SeedUnsafe(format!(
                        "cached seed {} contains disallowed entries",
                        seed.display()
                    )));
                }
                snapshot_dir_entries(&dest).map(Some)
            }
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("seed_to precheck failed: {err}")))??;

        let Some(pre_existing) = pre_existing else {
            return Ok(false);
        };

        if let Err(err) = CowFs::clone_dir(&seed_path, &resolved_dest, &opts.clone_options).await {
            let dest_cleanup = resolved_dest.clone();
            let _ = tokio::task::spawn_blocking(move || {
                clean_created_children_sync(&dest_cleanup, &pre_existing);
            })
            .await;
            return Err(err);
        }

        if !opts.strip_paths.is_empty() {
            let strip_paths = opts.strip_paths.clone();
            let dest_strip = resolved_dest.clone();
            let strip_res = tokio::task::spawn_blocking(move || {
                let res = strip_confined_paths_sync(&dest_strip, &strip_paths);
                if res.is_err() {
                    clean_created_children_sync(&dest_strip, &pre_existing);
                }
                res
            })
            .await
            .map_err(|err| WorkspaceError::IoError(format!("seed_to strip task failed: {err}")))?;
            strip_res?;
        }

        Ok(true)
    }

    /// Remove a cached seed `(namespace, key)` safely under its per-key OS lock.
    #[tracing::instrument(
        name = "workspace.seed.remove_seed",
        level = "debug",
        skip(self),
        fields(namespace = %namespace, key = %key)
    )]
    pub async fn remove_seed(&self, namespace: &str, key: &str) -> Result<(), WorkspaceError> {
        let seed_path = self.get_seed_path(namespace, key)?;
        let _guard = self.key_lock(namespace, key).acquire().await?;
        tokio::task::spawn_blocking(move || {
            remove_tree_sync(&seed_path).map_err(|err| {
                WorkspaceError::io(
                    format!("failed to remove seed {}", seed_path.display()),
                    &err,
                )
            })
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("remove_seed task failed: {err}")))?
    }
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

    #[tokio::test]
    async fn hash_lockfiles_and_compute_cache_seed_key_match_ts_semantics() {
        let dir = make_temp_dir("cadre-seed-hash");
        fs::write(dir.join("package-lock.json"), b"{\"lockfileVersion\":3}").unwrap();

        let hashes = hash_lockfiles(&dir, &["package-lock.json", "missing.lock"])
            .await
            .unwrap();
        let keys: Vec<&String> = hashes.keys().collect();
        assert_eq!(keys, vec!["package-lock.json"]);

        let escape_err = hash_lockfiles(&dir, &["../escape.lock"]).await.unwrap_err();
        assert_eq!(escape_err.code(), "WORKSPACE_SEED_UNSAFE");
        assert!(escape_err.to_string().contains("escapes root"));

        let abs_err = hash_lockfiles(&dir, &["/abs/path.lock"]).await.unwrap_err();
        assert_eq!(abs_err.code(), "WORKSPACE_SEED_UNSAFE");
        assert!(abs_err.to_string().contains("relative within root"));

        let k1 = compute_cache_seed_key(&CacheKeyInput {
            toolchain_version: "node-26".to_owned(),
            lockfile_hashes: BTreeMap::from([
                ("b".to_owned(), "2".to_owned()),
                ("a".to_owned(), "1".to_owned()),
            ]),
            build_profile: "release".to_owned(),
        });
        let k2 = compute_cache_seed_key(&CacheKeyInput {
            toolchain_version: "node-26".to_owned(),
            lockfile_hashes: BTreeMap::from([
                ("a".to_owned(), "1".to_owned()),
                ("b".to_owned(), "2".to_owned()),
            ]),
            build_profile: "release".to_owned(),
        });
        assert_eq!(k1, k2);
        // Verify exact SHA-256 parity with JS JSON.stringify({toolchainVersion,lockfileHashes,buildProfile}).
        let expected_json = r#"{"toolchainVersion":"node-26","lockfileHashes":{"a":"1","b":"2"},"buildProfile":"release"}"#;
        let mut h = Sha256::new();
        h.update(expected_json.as_bytes());
        assert_eq!(k1, hex::encode(h.finalize()));

        let _ = remove_tree_sync(&dir);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn seed_cache_promotes_overwrites_seeds_strips_and_validates_security() {
        let dir = make_temp_dir("cadre-seed-cache");
        let src = dir.join("src");
        let dest = dir.join("dest");
        let cache_dir = dir.join("cache");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("artifact.txt"), b"compiled-v1").unwrap();
        fs::write(src.join("sub/tmp.lock"), b"strip-me").unwrap();
        fs::write(src.join("run.sh"), b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cache = SeedCache::new(&cache_dir);

        // Invalid namespace / key segments are rejected with WORKSPACE_SEED_UNSAFE.
        for bad in ["", ".", "..", "a/b", "a\\b", "bad\0seg"] {
            assert_eq!(
                cache.get_seed_path(bad, "k").unwrap_err().code(),
                "WORKSPACE_SEED_UNSAFE"
            );
            assert_eq!(
                cache.get_seed_path("ns", bad).unwrap_err().code(),
                "WORKSPACE_SEED_UNSAFE"
            );
        }

        // Empty or nonexistent source returns Ok(false).
        let empty_src = dir.join("empty");
        fs::create_dir_all(&empty_src).unwrap();
        assert!(
            !cache
                .promote_from(
                    "build",
                    "k-empty",
                    &empty_src,
                    &SeedPromoteOptions::default()
                )
                .await
                .unwrap()
        );
        assert!(
            !cache
                .promote_from(
                    "build",
                    "k-missing",
                    &dir.join("nope"),
                    &SeedPromoteOptions::default()
                )
                .await
                .unwrap()
        );
        assert!(!cache.has_seed("build", "key1").await.unwrap());

        // Promote v1 with nested stripPaths + missing stripPath ignored.
        assert!(
            cache
                .promote_from(
                    "build",
                    "key1",
                    &src,
                    &SeedPromoteOptions {
                        strip_paths: vec!["sub/tmp.lock".to_owned(), "nonexistent/file".to_owned()],
                        ..SeedPromoteOptions::default()
                    }
                )
                .await
                .unwrap()
        );
        assert!(cache.has_seed("build", "key1").await.unwrap());

        // Overwrite existing seed (exercises atomic oldDir swap & cleanup).
        fs::write(src.join("artifact.txt"), b"compiled-v2").unwrap();
        assert!(
            cache
                .promote_from(
                    "build",
                    "key1",
                    &src,
                    &SeedPromoteOptions {
                        strip_paths: vec!["sub/tmp.lock".to_owned()],
                        ..SeedPromoteOptions::default()
                    }
                )
                .await
                .unwrap()
        );

        // Seed to destination and verify v2 + preexisting preservation + stripped file absent.
        fs::write(dest.join("preexisting.txt"), b"keep").unwrap();
        assert!(
            cache
                .seed_to("build", "key1", &dest, &SeedApplyOptions::default())
                .await
                .unwrap()
        );
        assert_eq!(
            fs::read_to_string(dest.join("artifact.txt")).unwrap(),
            "compiled-v2"
        );
        assert_eq!(
            fs::read_to_string(dest.join("preexisting.txt")).unwrap(),
            "keep"
        );
        assert!(!dest.join("sub/tmp.lock").exists());

        // Seeding with escaping stripPath returns WORKSPACE_SEED_UNSAFE and rolls back created files.
        let dest2 = dir.join("dest2");
        fs::create_dir_all(&dest2).unwrap();
        fs::write(dest2.join("preexisting.txt"), b"keep").unwrap();
        let err = cache
            .seed_to(
                "build",
                "key1",
                &dest2,
                &SeedApplyOptions {
                    strip_paths: vec!["../escape".to_owned()],
                    ..SeedApplyOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "WORKSPACE_SEED_UNSAFE");
        assert_eq!(
            fs::read_to_string(dest2.join("preexisting.txt")).unwrap(),
            "keep"
        );
        assert!(!dest2.join("artifact.txt").exists());

        // Missing seed or non-directory dest returns Ok(false).
        assert!(
            !cache
                .seed_to("build", "missing", &dest2, &SeedApplyOptions::default())
                .await
                .unwrap()
        );
        assert!(
            !cache
                .seed_to(
                    "build",
                    "key1",
                    &dir.join("nope"),
                    &SeedApplyOptions::default()
                )
                .await
                .unwrap()
        );

        cache.remove_seed("build", "key1").await.unwrap();
        assert!(!cache.has_seed("build", "key1").await.unwrap());

        let _ = remove_tree_sync(&dir);
    }

    #[tokio::test]
    async fn seed_sanitization_rejects_symlinks_hardlinks_and_dot_git() {
        let dir = make_temp_dir("cadre-seed-sanitize");
        let regular_file = dir.join("file.txt");
        fs::write(&regular_file, b"hi").unwrap();

        assert_eq!(
            sanitize_cloned_seed_tree(&regular_file).unwrap_err().code(),
            "WORKSPACE_SEED_UNSAFE"
        );
        assert!(has_disallowed_seed_entries(&regular_file));
        assert!(has_disallowed_seed_entries(&dir.join("missing")));

        // `.git` directory or file inside seed tree is rejected.
        let git_dir = dir.join("with-git");
        fs::create_dir_all(git_dir.join(".git")).unwrap();
        fs::write(git_dir.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
        assert_eq!(
            sanitize_cloned_seed_tree(&git_dir).unwrap_err().code(),
            "WORKSPACE_SEED_UNSAFE"
        );
        assert!(has_disallowed_seed_entries(&git_dir));

        #[cfg(unix)]
        {
            // Symlink rejected (absolute & relative).
            let sym_dir = dir.join("sym-dir");
            fs::create_dir_all(&sym_dir).unwrap();
            std::os::unix::fs::symlink(&regular_file, sym_dir.join("abs-link")).unwrap();
            assert_eq!(
                sanitize_cloned_seed_tree(&sym_dir).unwrap_err().code(),
                "WORKSPACE_SEED_UNSAFE"
            );
            assert!(has_disallowed_seed_entries(&sym_dir));

            // Hardlink (nlink > 1) rejected.
            let hl_dir = dir.join("hl-dir");
            fs::create_dir_all(&hl_dir).unwrap();
            fs::write(hl_dir.join("a.txt"), b"x").unwrap();
            fs::hard_link(hl_dir.join("a.txt"), hl_dir.join("b.txt")).unwrap();
            assert_eq!(
                sanitize_cloned_seed_tree(&hl_dir).unwrap_err().code(),
                "WORKSPACE_SEED_UNSAFE"
            );
            assert!(has_disallowed_seed_entries(&hl_dir));

            // Promoting an unsafe source rejects with WORKSPACE_SEED_UNSAFE and leaves no seed.
            let cache = SeedCache::new(dir.join("cache"));
            let promote_err = cache
                .promote_from("build", "bad-sym", &sym_dir, &SeedPromoteOptions::default())
                .await
                .unwrap_err();
            assert_eq!(promote_err.code(), "WORKSPACE_SEED_UNSAFE");
            assert!(!cache.has_seed("build", "bad-sym").await.unwrap());
        }

        let _ = remove_tree_sync(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn seed_cache_handles_concurrent_same_process_promotions_and_applies() {
        let dir = make_temp_dir("cadre-seed-concurrent");
        let cache = SeedCache::new(dir.join("cache"));

        let mut handles = Vec::new();
        for worker in 0..8usize {
            let cache_clone = cache.clone();
            let dir_clone = dir.clone();
            handles.push(tokio::spawn(async move {
                let src = dir_clone.join(format!("src-{worker}"));
                let dst = dir_clone.join(format!("dst-{worker}"));
                fs::create_dir_all(&src).unwrap();
                fs::create_dir_all(&dst).unwrap();
                let payload = format!("worker-{worker}-payload");
                fs::write(src.join("artifact.txt"), &payload).unwrap();

                assert!(
                    cache_clone
                        .promote_from("ns", "shared-key", &src, &SeedPromoteOptions::default())
                        .await
                        .unwrap()
                );
                assert!(
                    cache_clone
                        .seed_to("ns", "shared-key", &dst, &SeedApplyOptions::default())
                        .await
                        .unwrap()
                );
                let observed = fs::read_to_string(dst.join("artifact.txt")).unwrap();
                assert!(
                    observed.starts_with("worker-") && observed.ends_with("-payload"),
                    "corrupted seed payload observed: {observed:?}"
                );
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        assert!(cache.has_seed("ns", "shared-key").await.unwrap());

        let _ = remove_tree_sync(&dir);
    }

    /// Child-process worker invoked by `multiprocess_seed_cache_promotion_and_apply_is_race_free`.
    #[test]
    #[ignore = "helper entry point spawned by multiprocess_seed_cache_promotion_and_apply_is_race_free"]
    fn multiprocess_seed_cache_worker() {
        let Ok(cache_root) = std::env::var("CADRE_SEED_TEST_ROOT") else {
            return;
        };
        let worker_id = std::env::var("CADRE_SEED_TEST_WORKER").unwrap();
        let base_dir = PathBuf::from(std::env::var("CADRE_SEED_TEST_BASE").unwrap());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let cache = SeedCache::new(PathBuf::from(cache_root));
            for iter in 0..5usize {
                let src = base_dir.join(format!("src-{worker_id}-{iter}"));
                let dst = base_dir.join(format!("dst-{worker_id}-{iter}"));
                fs::create_dir_all(&src).unwrap();
                fs::create_dir_all(&dst).unwrap();
                fs::write(src.join("meta.txt"), format!("w={worker_id};i={iter}")).unwrap();
                fs::write(src.join("blob.bin"), vec![0xABu8; 4096]).unwrap();

                assert!(
                    cache
                        .promote_from("mp", "shared", &src, &SeedPromoteOptions::default())
                        .await
                        .unwrap()
                );
                assert!(
                    cache
                        .seed_to("mp", "shared", &dst, &SeedApplyOptions::default())
                        .await
                        .unwrap()
                );
                let meta = fs::read_to_string(dst.join("meta.txt")).unwrap();
                assert!(meta.starts_with("w=") && meta.contains(";i="));
                assert_eq!(fs::read(dst.join("blob.bin")).unwrap().len(), 4096);
            }
        });
    }

    #[test]
    fn multiprocess_seed_cache_promotion_and_apply_is_race_free() {
        let dir = make_temp_dir("cadre-seed-multiproc");
        let cache_root = dir.join("cache");
        let exe = std::env::current_exe().unwrap();

        let mut children = Vec::new();
        for worker in 0..4usize {
            let child = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "cow::tests::multiprocess_seed_cache_worker",
                    "--ignored",
                    "--nocapture",
                ])
                .env("CADRE_SEED_TEST_ROOT", &cache_root)
                .env("CADRE_SEED_TEST_BASE", &dir)
                .env("CADRE_SEED_TEST_WORKER", worker.to_string())
                .spawn()
                .expect("failed to spawn seed cache worker");
            children.push(child);
        }

        for mut child in children {
            let status = child.wait().unwrap();
            assert!(status.success(), "seed cache worker failed: {status}");
        }

        // Verify no leftover `.tmp-*` or `.old-*` staging directories in namespace dir.
        let ns_dir = cache_root.join("mp");
        let leftovers: Vec<String> = fs::read_dir(&ns_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-") || name.contains(".old-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover temp staging dirs after concurrent multi-process promotion: {leftovers:?}"
        );
        assert!(ns_dir.join("shared/meta.txt").is_file());

        let _ = remove_tree_sync(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clone_dir_and_recursive_copy_preserve_readonly_subdirs_bottom_up() {
        use std::os::unix::fs::PermissionsExt;

        let root = make_temp_dir("cadre-cow-ro-dir");
        let src = root.join("src");
        let outer_ro = src.join("ro-outer");
        let inner_ro = outer_ro.join("ro-inner");
        fs::create_dir_all(&inner_ro).unwrap();
        let file = inner_ro.join("locked.txt");
        fs::write(&file, b"immutable payload").unwrap();

        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&inner_ro, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&outer_ro, fs::Permissions::from_mode(0o555)).unwrap();

        // 1. Public CowFs::clone_dir (macOS clonefile / Linux FICLONE / Windows fallback).
        let dest_cow = root.join("dest-cow");
        CowFs::clone_dir(&src, &dest_cow, &CloneOptions::default())
            .await
            .expect("cloning read-only subdirectories must succeed");
        assert_eq!(
            fs::read_to_string(dest_cow.join("ro-outer/ro-inner/locked.txt")).unwrap(),
            "immutable payload"
        );
        assert_eq!(
            fs::metadata(dest_cow.join("ro-outer"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        assert_eq!(
            fs::metadata(dest_cow.join("ro-outer/ro-inner"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );

        // 2. Also directly test `copy_dir_recursive_sync` on non-Linux so the fallback
        //    bottom-up permission restoration path is verified on macOS too.
        #[cfg(not(target_os = "linux"))]
        {
            let dest_copy = root.join("dest-copy");
            copy_dir_recursive_sync(&src, &dest_copy, None, None)
                .expect("recursive copy of read-only subdirectories must succeed");
            assert_eq!(
                fs::read_to_string(dest_copy.join("ro-outer/ro-inner/locked.txt")).unwrap(),
                "immutable payload"
            );
            assert_eq!(
                fs::metadata(dest_copy.join("ro-outer"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o555
            );
            assert_eq!(
                fs::metadata(dest_copy.join("ro-outer/ro-inner"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o555
            );
        }

        let _ = remove_tree_sync(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clone_dir_merge_does_not_follow_external_symlink_and_replaces_file_collision() {
        let root = make_temp_dir("cadre-cow-merge-escape");
        let outside = root.join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("sentinel.txt"), b"original").unwrap();

        let src = root.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(src.join("file-becomes-dir")).unwrap();
        fs::write(src.join("sub/injected.txt"), b"from-src").unwrap();
        fs::write(src.join("file-becomes-dir/inside.txt"), b"dir-now").unwrap();

        // 1. Test `CowFs::clone_dir` merge.
        let dest = root.join("dest-cow");
        fs::create_dir_all(&dest).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("sub")).unwrap();
        fs::write(dest.join("file-becomes-dir"), b"stale file").unwrap();

        CowFs::clone_dir(&src, &dest, &CloneOptions::default())
            .await
            .expect("merge over symlink and file collision must succeed safely");
        assert!(
            !outside.join("injected.txt").exists(),
            "external symlink target must NOT be written into"
        );
        assert_eq!(
            fs::read_to_string(outside.join("sentinel.txt")).unwrap(),
            "original"
        );
        let sub_meta = fs::symlink_metadata(dest.join("sub")).unwrap();
        assert!(!sub_meta.file_type().is_symlink() && sub_meta.is_dir());
        assert_eq!(
            fs::read_to_string(dest.join("sub/injected.txt")).unwrap(),
            "from-src"
        );
        assert_eq!(
            fs::read_to_string(dest.join("file-becomes-dir/inside.txt")).unwrap(),
            "dir-now"
        );

        // 2. Directly test `copy_dir_recursive_sync` fallback merge on non-Linux.
        #[cfg(not(target_os = "linux"))]
        {
            let dest_copy = root.join("dest-copy");
            fs::create_dir_all(&dest_copy).unwrap();
            std::os::unix::fs::symlink(&outside, dest_copy.join("sub")).unwrap();
            fs::write(dest_copy.join("file-becomes-dir"), b"stale file").unwrap();

            copy_dir_recursive_sync(&src, &dest_copy, None, None)
                .expect("recursive copy merge over symlink and file collision must succeed safely");
            assert!(
                !outside.join("injected.txt").exists(),
                "fallback recursive copy must NOT write into external symlink target"
            );
            let sub_meta2 = fs::symlink_metadata(dest_copy.join("sub")).unwrap();
            assert!(!sub_meta2.file_type().is_symlink() && sub_meta2.is_dir());
            assert_eq!(
                fs::read_to_string(dest_copy.join("sub/injected.txt")).unwrap(),
                "from-src"
            );
            assert_eq!(
                fs::read_to_string(dest_copy.join("file-becomes-dir/inside.txt")).unwrap(),
                "dir-now"
            );
        }

        let _ = remove_tree_sync(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clone_dir_follows_symlinked_src_root_while_preserving_internal_symlinks() {
        let root = make_temp_dir("cadre-cow-src-symlink");
        let real_src = root.join("real-src");
        fs::create_dir_all(&real_src).unwrap();
        fs::write(real_src.join("data.txt"), b"payload").unwrap();
        std::os::unix::fs::symlink("data.txt", real_src.join("internal-link.txt")).unwrap();

        let src_link = root.join("src-link");
        std::os::unix::fs::symlink(&real_src, &src_link).unwrap();

        let dest = root.join("dest");
        CowFs::clone_dir(&src_link, &dest, &CloneOptions::default())
            .await
            .expect("cloning through a top-level symlinked source dir must succeed");

        let dest_meta = fs::symlink_metadata(&dest).unwrap();
        assert!(
            !dest_meta.file_type().is_symlink() && dest_meta.is_dir(),
            "dest must be a real directory, not a cloned top-level symlink"
        );
        assert_eq!(
            fs::read_to_string(dest.join("data.txt")).unwrap(),
            "payload"
        );
        let internal_meta = fs::symlink_metadata(dest.join("internal-link.txt")).unwrap();
        assert!(
            internal_meta.file_type().is_symlink(),
            "symlinks inside src must be preserved as symlinks"
        );
        assert_eq!(
            fs::read_link(dest.join("internal-link.txt")).unwrap(),
            PathBuf::from("data.txt")
        );

        let _ = remove_tree_sync(&root);
    }

    #[cfg(unix)]
    #[test]
    fn remove_tree_sync_does_not_mutate_symlink_target_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = make_temp_dir("cadre-rm-symlink-perms");
        let outside_ro = root.join("outside-ro.txt");
        fs::write(&outside_ro, b"secret").unwrap();
        fs::set_permissions(&outside_ro, fs::Permissions::from_mode(0o444)).unwrap();

        let link = root.join("link-to-outside.txt");
        std::os::unix::fs::symlink(&outside_ro, &link).unwrap();

        remove_tree_sync(&link).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(
            fs::metadata(&outside_ro).unwrap().permissions().mode() & 0o777,
            0o444,
            "removing a symlink must NOT make its external target writable"
        );

        let _ = remove_tree_sync(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hash_lockfiles_rejects_symlink_escapes_and_allows_in_tree_symlinks() {
        let root = make_temp_dir("cadre-hash-lockfiles-sym");
        let worktree = root.join("worktree");
        let outside_dir = root.join("outside");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let outside_secret = outside_dir.join("secret.lock");
        fs::write(&outside_secret, b"top-secret").unwrap();

        // Direct symlink escaping worktree root.
        std::os::unix::fs::symlink(&outside_secret, worktree.join("Cargo.lock")).unwrap();
        let err = hash_lockfiles(&worktree, &["Cargo.lock"])
            .await
            .unwrap_err();
        assert_eq!(err.code(), "WORKSPACE_SEED_UNSAFE");

        // Symlinked parent directory escaping worktree root (existing & missing target).
        std::os::unix::fs::symlink(&outside_dir, worktree.join("linked-sub")).unwrap();
        let err_parent = hash_lockfiles(&worktree, &["linked-sub/secret.lock"])
            .await
            .unwrap_err();
        assert_eq!(err_parent.code(), "WORKSPACE_SEED_UNSAFE");

        let err_parent_missing = hash_lockfiles(&worktree, &["linked-sub/nonexistent.lock"])
            .await
            .unwrap_err();
        assert_eq!(err_parent_missing.code(), "WORKSPACE_SEED_UNSAFE");

        // Nested missing subdirectory under an escaping symlink must also be rejected.
        let err_nested_missing =
            hash_lockfiles(&worktree, &["linked-sub/missing-subdir/Cargo.lock"])
                .await
                .unwrap_err();
        assert_eq!(err_nested_missing.code(), "WORKSPACE_SEED_UNSAFE");

        // Normal missing nested subdirectory inside worktree root is simply omitted.
        let missing_inside = hash_lockfiles(&worktree, &["no-such-dir/nested/Cargo.lock"])
            .await
            .unwrap();
        assert!(missing_inside.is_empty());

        // In-tree symlink stays within worktree root and hashes cleanly.
        fs::write(worktree.join("real.lock"), b"lock-data").unwrap();
        std::os::unix::fs::symlink("real.lock", worktree.join("in-tree.lock")).unwrap();
        let hashes = hash_lockfiles(&worktree, &["in-tree.lock"]).await.unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(hashes.contains_key("in-tree.lock"));

        let _ = remove_tree_sync(&root);
    }

    #[test]
    fn seed_sanitization_rejects_case_variant_dot_git_entries() {
        let dir = make_temp_dir("cadre-seed-dotgit-case");

        for variant in [".GIT", ".Git", ".gIt"] {
            let tree = dir.join(format!("tree-{variant}"));
            fs::create_dir_all(tree.join(variant)).unwrap();
            fs::write(tree.join(variant).join("HEAD"), b"ref: refs/heads/main\n").unwrap();

            assert_eq!(
                sanitize_cloned_seed_tree(&tree).unwrap_err().code(),
                "WORKSPACE_SEED_UNSAFE",
                "sanitize_cloned_seed_tree must reject {variant}"
            );
            assert!(
                has_disallowed_seed_entries(&tree),
                "has_disallowed_seed_entries must reject {variant}"
            );
        }

        let _ = remove_tree_sync(&dir);
    }
}
