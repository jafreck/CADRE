//! Internal copy-on-write `SeedCache`, deterministic lockfile hashing, and tree sanitization.
//!
//! Uses platform-native copy-on-write primitives where available:
//! - macOS: APFS `clonefile(2)` with fallback on `EXDEV`/`ENOTSUP`
//! - Linux: `FICLONE` ioctl per file with fallback when reflinks are unsupported
//! - Windows / other platforms: safe recursive copy fallback
//!
//! All staged and hydrated trees pass through [`sanitize_tree`], which strips escaping
//! symlinks, special files (FIFOs/sockets/devices), and Unix `setuid`/`setgid` mode bits.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use cadre_sandbox::{
    canonicalize_existing, canonicalize_or_normalize, ensure_no_symlink_components,
    reject_symlink_escape, remove_tree_force, validate_relative_subpath,
};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

use crate::error::{Result, WorkspaceError};
use crate::lock::AsyncFileLock;
use crate::types::SeedConfig;

const SEED_LOCK_FILENAME: &str = ".cadre-seed.lock";
const ENTRIES_DIR: &str = "entries";
const STAGING_DIR: &str = "staging";

/// Underlying mechanism used to clone a directory tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneMethod {
    /// macOS APFS `clonefile(2)`.
    ApfsClonefile,
    /// Linux `FICLONE` reflink ioctl.
    LinuxReflink,
    /// Portable recursive file copy fallback.
    CopyFallback,
}

/// Counters produced by [`sanitize_tree`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SanitizeReport {
    /// Escaping or cyclic symlinks removed.
    pub stripped_symlinks: usize,
    /// Special files (FIFOs, sockets, block/char devices) removed.
    pub stripped_special_files: usize,
    /// Files or directories whose Unix `setuid`/`setgid` bits were stripped.
    pub stripped_mode_bits: usize,
}

/// Result of hydrating a workspace from [`SeedCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrateResult {
    /// Whether an existing cache entry was found and applied.
    pub hit: bool,
    /// Clone mechanism used (if `hit` is `true`).
    pub method: Option<CloneMethod>,
    /// Workspace directories populated by hydration.
    pub hydrated_dirs: Vec<PathBuf>,
}

/// Copy-on-write dependency/artifact seed cache scoped to a [`SeedConfig`].
#[derive(Debug, Clone)]
pub struct SeedCache {
    config: SeedConfig,
}

impl SeedCache {
    pub fn new(config: SeedConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &SeedConfig {
        &self.config
    }

    /// Computes the deterministic SHA-256 `seed_key` for `workspace_root` based on
    /// `config.lockfiles`, `config.seed_dirs`, and optional `config.key_prefix`.
    ///
    /// Returns `Ok(None)` when `seed_dirs` is empty, when `lockfiles` are configured
    /// but none exist in `workspace_root`, or when both `lockfiles` and `key_prefix`
    /// are absent.
    pub fn compute_key(&self, workspace_root: &Path) -> Result<Option<String>> {
        compute_seed_key(workspace_root, &self.config)
    }

    /// Hydrates configured `seed_dirs` from the cache into `workspace_root`.
    ///
    /// When `only_missing` is `true`, existing directories in `workspace_root` are left
    /// untouched (useful when resuming an existing branch worktree).
    pub async fn hydrate(
        &self,
        workspace_root: &Path,
        seed_key: &str,
        only_missing: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<HydrateResult> {
        validate_seed_key(seed_key)?;
        let seed_dirs = validate_seed_dirs(&self.config.seed_dirs)?;
        if seed_dirs.is_empty() {
            return Ok(HydrateResult {
                hit: false,
                method: None,
                hydrated_dirs: Vec::new(),
            });
        }

        let cache_dir = canonicalize_or_normalize(&self.config.cache_dir)?;
        let entry_dir = cache_dir.join(ENTRIES_DIR).join(seed_key);
        if !entry_dir.exists() {
            return Ok(HydrateResult {
                hit: false,
                method: None,
                hydrated_dirs: Vec::new(),
            });
        }

        let lock_path = cache_dir.join(SEED_LOCK_FILENAME);
        let _lock = AsyncFileLock::acquire(&lock_path, None, cancel).await?;

        if !entry_dir.is_dir() {
            return Ok(HydrateResult {
                hit: false,
                method: None,
                hydrated_dirs: Vec::new(),
            });
        }

        let ws_root = canonicalize_existing(workspace_root)?;
        tokio::task::spawn_blocking(move || {
            let mut method: Option<CloneMethod> = None;
            let mut hydrated_dirs = Vec::new();

            for rel_dir in &seed_dirs {
                let src = entry_dir.join(rel_dir);
                if !src.is_dir() {
                    continue;
                }

                ensure_no_symlink_components(&ws_root, rel_dir)?;
                let dst = ws_root.join(rel_dir);
                reject_symlink_escape(&ws_root, &dst)?;

                if only_missing && fs::symlink_metadata(&dst).is_ok() {
                    continue;
                }

                remove_existing_target(&dst)?;
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        WorkspaceError::io(
                            format!("failed to create parent dir {}", parent.display()),
                            &err,
                        )
                    })?;
                }

                let used = clone_dir_cow(&src, &dst)?;
                let report = sanitize_tree(&dst)?;
                debug!(
                    src = %src.display(),
                    dst = %dst.display(),
                    ?used,
                    ?report,
                    "hydrated seed directory"
                );
                method = Some(used);
                hydrated_dirs.push(dst);
            }

            Ok(HydrateResult {
                hit: !hydrated_dirs.is_empty(),
                method,
                hydrated_dirs,
            })
        })
        .await
        .map_err(|err| WorkspaceError::seed_error(format!("seed hydration task failed: {err}")))?
    }

    /// Atomically promotes configured `seed_dirs` from `workspace_root` into the cache
    /// under `seed_key`.
    ///
    /// Returns `Ok(true)` if a new cache entry was published, or `Ok(false)` if no
    /// configured `seed_dirs` existed in `workspace_root` or an entry for `seed_key`
    /// already existed.
    pub async fn promote(
        &self,
        workspace_root: &Path,
        seed_key: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool> {
        validate_seed_key(seed_key)?;
        let seed_dirs = validate_seed_dirs(&self.config.seed_dirs)?;
        if seed_dirs.is_empty() {
            return Ok(false);
        }

        let ws_root = canonicalize_existing(workspace_root)?;
        let cache_dir = canonicalize_or_normalize(&self.config.cache_dir)?;
        let entries_root = cache_dir.join(ENTRIES_DIR);
        let final_dir = entries_root.join(seed_key);

        if final_dir.exists() {
            return Ok(false);
        }

        // Stage into a sibling directory on the same filesystem outside the lock
        // so slow copy fallbacks do not block concurrent workers.
        let staging_dir = cache_dir.join(STAGING_DIR).join(Uuid::new_v4().to_string());
        let staging_for_task = staging_dir.clone();
        let ws_for_task = ws_root.clone();

        let staged_any = tokio::task::spawn_blocking(move || {
            stage_seed_dirs(&ws_for_task, &staging_for_task, &seed_dirs)
        })
        .await
        .map_err(|err| WorkspaceError::seed_error(format!("seed staging task failed: {err}")))?;

        let staged_any = match staged_any {
            Ok(v) => v,
            Err(err) => {
                let _ = remove_tree_force(&staging_dir);
                return Err(err);
            }
        };

        if !staged_any {
            let _ = remove_tree_force(&staging_dir);
            return Ok(false);
        }

        // Acquire the cross-process cache lock and publish atomically via rename.
        let lock_path = cache_dir.join(SEED_LOCK_FILENAME);
        let _lock = match AsyncFileLock::acquire(&lock_path, None, cancel).await {
            Ok(guard) => guard,
            Err(err) => {
                let _ = remove_tree_force(&staging_dir);
                return Err(err);
            }
        };

        tokio::task::spawn_blocking(move || -> Result<bool> {
            fs::create_dir_all(&entries_root).map_err(|err| {
                WorkspaceError::io(
                    format!(
                        "failed to create cache entries dir {}",
                        entries_root.display()
                    ),
                    &err,
                )
            })?;

            if final_dir.exists() {
                let _ = remove_tree_force(&staging_dir);
                return Ok(false);
            }

            if let Err(err) = fs::rename(&staging_dir, &final_dir) {
                let _ = remove_tree_force(&staging_dir);
                return Err(WorkspaceError::io(
                    format!(
                        "failed to atomically promote seed cache entry to {}",
                        final_dir.display()
                    ),
                    &err,
                ));
            }
            Ok(true)
        })
        .await
        .map_err(|err| WorkspaceError::seed_error(format!("seed publish task failed: {err}")))?
    }

    /// Removes all cached seed entries and leftover staging directories under `cache_dir`.
    pub async fn prune_all(&self, cancel: Option<&CancellationToken>) -> Result<Vec<PathBuf>> {
        let cache_dir = canonicalize_or_normalize(&self.config.cache_dir)?;
        if !cache_dir.exists() {
            return Ok(Vec::new());
        }

        let lock_path = cache_dir.join(SEED_LOCK_FILENAME);
        let _lock = AsyncFileLock::acquire(&lock_path, None, cancel).await?;

        tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>> {
            let mut removed = Vec::new();
            let entries_root = cache_dir.join(ENTRIES_DIR);
            if entries_root.is_dir() {
                for entry in fs::read_dir(&entries_root).map_err(|err| {
                    WorkspaceError::io(
                        format!("failed to list seed entries {}", entries_root.display()),
                        &err,
                    )
                })? {
                    let entry = entry.map_err(|err| {
                        WorkspaceError::io("failed to read seed cache entry", &err)
                    })?;
                    let path = entry.path();
                    remove_tree_force(&path).map_err(|err| {
                        WorkspaceError::io(
                            format!("failed to remove seed entry {}", path.display()),
                            &err,
                        )
                    })?;
                    removed.push(path);
                }
            }

            let staging_root = cache_dir.join(STAGING_DIR);
            if staging_root.is_dir() {
                let _ = remove_tree_force(&staging_root);
            }

            removed.sort();
            Ok(removed)
        })
        .await
        .map_err(|err| WorkspaceError::seed_error(format!("seed prune task failed: {err}")))?
    }
}

fn stage_seed_dirs(ws_root: &Path, staging_dir: &Path, seed_dirs: &[PathBuf]) -> Result<bool> {
    let mut copied_any = false;
    for rel_dir in seed_dirs {
        ensure_no_symlink_components(ws_root, rel_dir)?;
        let src = ws_root.join(rel_dir);
        let meta = match fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(WorkspaceError::io(
                    format!("failed to inspect seed dir {}", src.display()),
                    &e,
                ));
            }
        };
        if meta.file_type().is_symlink() {
            return Err(WorkspaceError::policy_violation(format!(
                "seed directory must not be a symlink: {}",
                src.display()
            )));
        }
        if !meta.is_dir() {
            return Err(WorkspaceError::seed_error(format!(
                "seed path is not a directory: {}",
                src.display()
            )));
        }
        reject_symlink_escape(ws_root, &src)?;

        let dst = staging_dir.join(rel_dir);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                WorkspaceError::io(
                    format!("failed to create staging parent {}", parent.display()),
                    &err,
                )
            })?;
        }
        clone_dir_cow(&src, &dst)?;
        let report = sanitize_tree(&dst)?;
        debug!(
            src = %src.display(),
            dst = %dst.display(),
            ?report,
            "staged and sanitized seed directory"
        );
        copied_any = true;
    }
    Ok(copied_any)
}

/// Computes a deterministic SHA-256 seed key from `workspace_root` and `seed_cfg`.
pub fn compute_seed_key(workspace_root: &Path, seed_cfg: &SeedConfig) -> Result<Option<String>> {
    let seed_dirs = validate_seed_dirs(&seed_cfg.seed_dirs)?;
    if seed_dirs.is_empty() {
        return Ok(None);
    }

    let lockfiles = validate_lockfiles(&seed_cfg.lockfiles)?;
    if lockfiles.is_empty() && seed_cfg.key_prefix.is_none() {
        return Ok(None);
    }

    let canon_ws = canonicalize_existing(workspace_root)?;
    let mut hasher = Sha256::new();
    hasher.update(b"cadre-seed-v1\0");

    if let Some(prefix) = &seed_cfg.key_prefix {
        hasher.update(b"prefix\0");
        hasher.update((prefix.len() as u64).to_le_bytes());
        hasher.update(prefix.as_bytes());
    }

    for dir in &seed_dirs {
        let norm = normalize_rel_for_hash(dir);
        hasher.update(b"seed-dir\0");
        hasher.update((norm.len() as u64).to_le_bytes());
        hasher.update(norm.as_bytes());
    }

    let mut found_lockfiles = 0usize;
    let mut buf = vec![0u8; 64 * 1024];

    for rel in &lockfiles {
        let norm = normalize_rel_for_hash(rel);
        hasher.update(b"lockfile\0");
        hasher.update((norm.len() as u64).to_le_bytes());
        hasher.update(norm.as_bytes());

        let candidate = canon_ws.join(rel);
        reject_symlink_escape(&canon_ws, &candidate)?;

        match fs::metadata(&candidate) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(WorkspaceError::seed_error(format!(
                        "lockfile path is not a regular file: {}",
                        candidate.display()
                    )));
                }
                found_lockfiles += 1;
                hasher.update(b"present\0");
                hasher.update(meta.len().to_le_bytes());

                let mut file = File::open(&candidate).map_err(|err| {
                    WorkspaceError::io(
                        format!("failed to open lockfile {}", candidate.display()),
                        &err,
                    )
                })?;
                loop {
                    let read = file.read(&mut buf).map_err(|err| {
                        WorkspaceError::io(
                            format!("failed to read lockfile {}", candidate.display()),
                            &err,
                        )
                    })?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buf[..read]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                hasher.update(b"missing\0");
            }
            Err(err) => {
                return Err(WorkspaceError::io(
                    format!("failed to inspect lockfile {}", candidate.display()),
                    &err,
                ));
            }
        }
    }

    if !lockfiles.is_empty() && found_lockfiles == 0 {
        return Ok(None);
    }

    let digest = encode_hex(&hasher.finalize());
    if let Some(prefix) = &seed_cfg.key_prefix {
        let slug = sanitize_key_prefix(prefix);
        if !slug.is_empty() {
            return Ok(Some(format!("{slug}-{digest}")));
        }
    }
    Ok(Some(digest))
}

/// Clones directory `src` to `dst` using the fastest safe copy-on-write primitive
/// supported by the current OS and filesystem, falling back to recursive copy.
pub fn clone_dir_cow(src: &Path, dst: &Path) -> Result<CloneMethod> {
    let meta = fs::symlink_metadata(src).map_err(|err| {
        WorkspaceError::io(format!("failed to inspect source {}", src.display()), &err)
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(WorkspaceError::seed_error(format!(
            "clone source must be a genuine directory: {}",
            src.display()
        )));
    }
    if fs::symlink_metadata(dst).is_ok() {
        return Err(WorkspaceError::already_exists(format!(
            "clone destination already exists: {}",
            dst.display()
        )));
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            WorkspaceError::io(
                format!("failed to create destination parent {}", parent.display()),
                &err,
            )
        })?;
    }

    clone_dir_platform(src, dst)
}

#[cfg(target_os = "macos")]
fn clone_dir_platform(src: &Path, dst: &Path) -> Result<CloneMethod> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const CLONE_NOFOLLOW: u32 = 0x0001;

    unsafe extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
        -> libc::c_int;
    }

    let src_c = CString::new(src.as_os_str().as_bytes()).map_err(|_| {
        WorkspaceError::invalid_path(format!("source path contains NUL: {}", src.display()))
    })?;
    let dst_c = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
        WorkspaceError::invalid_path(format!("destination path contains NUL: {}", dst.display()))
    })?;

    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings.
    let rc = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        return Ok(CloneMethod::ApfsClonefile);
    }

    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code)
            if code == libc::EXDEV
                || code == libc::ENOTSUP
                || code == libc::EOPNOTSUPP
                || code == libc::ENOSYS
                || code == libc::EINVAL =>
        {
            let _ = remove_tree_force(dst);
            copy_dir_recursive(src, dst)?;
            Ok(CloneMethod::CopyFallback)
        }
        _ => Err(WorkspaceError::io(
            format!(
                "APFS clonefile failed from {} to {}",
                src.display(),
                dst.display()
            ),
            &err,
        )),
    }
}

#[cfg(target_os = "linux")]
fn clone_dir_platform(src: &Path, dst: &Path) -> Result<CloneMethod> {
    let mut used_reflink = false;
    copy_dir_linux_reflink(src, dst, &mut used_reflink)?;
    Ok(if used_reflink {
        CloneMethod::LinuxReflink
    } else {
        CloneMethod::CopyFallback
    })
}

#[cfg(target_os = "linux")]
fn copy_dir_linux_reflink(src: &Path, dst: &Path, used_reflink: &mut bool) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
    use std::os::unix::io::AsRawFd;

    // `_IOW(0x94, 9, int)` — Linux Btrfs/XFS/overlayfs `FICLONE` ioctl number.
    const FICLONE: libc::c_ulong = 0x4004_9409;

    let src_meta = fs::symlink_metadata(src)
        .map_err(|err| WorkspaceError::io(format!("failed to stat {}", src.display()), &err))?;
    fs::create_dir(dst).map_err(|err| {
        WorkspaceError::io(format!("failed to create dir {}", dst.display()), &err)
    })?;

    for entry in fs::read_dir(src)
        .map_err(|err| WorkspaceError::io(format!("failed to read dir {}", src.display()), &err))?
    {
        let entry =
            entry.map_err(|err| WorkspaceError::io("failed to read directory entry", &err))?;
        let entry_src = entry.path();
        let entry_dst = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&entry_src).map_err(|err| {
            WorkspaceError::io(format!("failed to stat {}", entry_src.display()), &err)
        })?;
        let ft = meta.file_type();

        if ft.is_symlink() {
            let target = fs::read_link(&entry_src).map_err(|err| {
                WorkspaceError::io(format!("failed to readlink {}", entry_src.display()), &err)
            })?;
            symlink(&target, &entry_dst).map_err(|err| {
                WorkspaceError::io(
                    format!("failed to create symlink {}", entry_dst.display()),
                    &err,
                )
            })?;
        } else if ft.is_dir() {
            copy_dir_linux_reflink(&entry_src, &entry_dst, used_reflink)?;
        } else if ft.is_file() {
            let mut src_file = File::open(&entry_src).map_err(|err| {
                WorkspaceError::io(format!("failed to open {}", entry_src.display()), &err)
            })?;
            let mut dst_file = File::create(&entry_dst).map_err(|err| {
                WorkspaceError::io(format!("failed to create {}", entry_dst.display()), &err)
            })?;

            // SAFETY: Both descriptors are valid open regular files.
            let rc =
                unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE as _, src_file.as_raw_fd()) };
            if rc == 0 {
                *used_reflink = true;
            } else {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(code)
                        if code == libc::EXDEV
                            || code == libc::EOPNOTSUPP
                            || code == libc::ENOTSUP
                            || code == libc::EINVAL
                            || code == libc::EBADF
                            || code == libc::EPERM
                            || code == libc::EACCES
                            || code == libc::ENOSYS =>
                    {
                        io::copy(&mut src_file, &mut dst_file).map_err(|copy_err| {
                            WorkspaceError::io(
                                format!(
                                    "failed to copy {} to {}",
                                    entry_src.display(),
                                    entry_dst.display()
                                ),
                                &copy_err,
                            )
                        })?;
                    }
                    _ => {
                        return Err(WorkspaceError::io(
                            format!(
                                "FICLONE failed from {} to {}",
                                entry_src.display(),
                                entry_dst.display()
                            ),
                            &err,
                        ));
                    }
                }
            }

            let sanitized_mode = meta.permissions().mode() & !0o6000;
            fs::set_permissions(&entry_dst, fs::Permissions::from_mode(sanitized_mode)).map_err(
                |err| {
                    WorkspaceError::io(
                        format!("failed to set permissions on {}", entry_dst.display()),
                        &err,
                    )
                },
            )?;
        } else if ft.is_fifo() || ft.is_socket() || ft.is_char_device() || ft.is_block_device() {
            // Never copy special files.
        }
    }

    let dir_mode = (src_meta.permissions().mode() & !0o6000) | 0o700;
    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(dir_mode));
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_dir_platform(src: &Path, dst: &Path) -> Result<CloneMethod> {
    copy_dir_recursive(src, dst)?;
    Ok(CloneMethod::CopyFallback)
}

#[cfg(not(target_os = "linux"))]
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    let src_meta = fs::symlink_metadata(src)
        .map_err(|err| WorkspaceError::io(format!("failed to stat {}", src.display()), &err))?;
    fs::create_dir(dst).map_err(|err| {
        WorkspaceError::io(format!("failed to create dir {}", dst.display()), &err)
    })?;

    for entry in fs::read_dir(src)
        .map_err(|err| WorkspaceError::io(format!("failed to read dir {}", src.display()), &err))?
    {
        let entry =
            entry.map_err(|err| WorkspaceError::io("failed to read directory entry", &err))?;
        let entry_src = entry.path();
        let entry_dst = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&entry_src).map_err(|err| {
            WorkspaceError::io(format!("failed to stat {}", entry_src.display()), &err)
        })?;
        let ft = meta.file_type();

        if ft.is_symlink() {
            copy_symlink(&entry_src, &entry_dst)?;
        } else if ft.is_dir() {
            copy_dir_recursive(&entry_src, &entry_dst)?;
        } else if ft.is_file() {
            fs::copy(&entry_src, &entry_dst).map_err(|err| {
                WorkspaceError::io(
                    format!(
                        "failed to copy {} to {}",
                        entry_src.display(),
                        entry_dst.display()
                    ),
                    &err,
                )
            })?;
            apply_sanitized_file_mode(&entry_dst, &meta)?;
        }
        // Special files (FIFOs, sockets, devices) are skipped intentionally.
    }

    apply_sanitized_dir_mode(dst, &src_meta);
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn copy_symlink(src: &Path, dst: &Path) -> Result<()> {
    let target = fs::read_link(src)
        .map_err(|err| WorkspaceError::io(format!("failed to readlink {}", src.display()), &err))?;
    std::os::unix::fs::symlink(&target, dst).map_err(|err| {
        WorkspaceError::io(format!("failed to create symlink {}", dst.display()), &err)
    })
}

#[cfg(windows)]
fn copy_symlink(src: &Path, dst: &Path) -> Result<()> {
    let target = fs::read_link(src)
        .map_err(|err| WorkspaceError::io(format!("failed to readlink {}", src.display()), &err))?;
    let is_dir = fs::metadata(src).is_ok_and(|m| m.is_dir());
    let res = if is_dir {
        std::os::windows::fs::symlink_dir(&target, dst)
    } else {
        std::os::windows::fs::symlink_file(&target, dst)
    };
    if let Err(err) = res {
        // Unprivileged Windows accounts cannot create symlinks; skip gracefully.
        debug!(
            src = %src.display(),
            dst = %dst.display(),
            %err,
            "skipping symlink during Windows copy fallback"
        );
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn apply_sanitized_file_mode(dst: &Path, meta: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let sanitized = meta.permissions().mode() & !0o6000;
    fs::set_permissions(dst, fs::Permissions::from_mode(sanitized)).map_err(|err| {
        WorkspaceError::io(
            format!("failed to set permissions on {}", dst.display()),
            &err,
        )
    })
}

#[cfg(windows)]
fn apply_sanitized_file_mode(_dst: &Path, _meta: &fs::Metadata) -> Result<()> {
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn apply_sanitized_dir_mode(dst: &Path, meta: &fs::Metadata) {
    use std::os::unix::fs::PermissionsExt;

    let mode = (meta.permissions().mode() & !0o6000) | 0o700;
    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
}

#[cfg(windows)]
fn apply_sanitized_dir_mode(_dst: &Path, _meta: &fs::Metadata) {}

/// Walks `tree_root` without following symlinks and enforces security invariants:
/// - Strips symlinks whose targets escape `tree_root` (including cyclic or invalid links).
/// - Strips special files (FIFOs, Unix domain sockets, character/block devices).
/// - Strips Unix `setuid` (`0o4000`) and `setgid` (`0o2000`) mode bits on files and directories.
pub fn sanitize_tree(tree_root: &Path) -> Result<SanitizeReport> {
    let root_meta = fs::symlink_metadata(tree_root).map_err(|err| {
        WorkspaceError::io(
            format!("failed to inspect tree root {}", tree_root.display()),
            &err,
        )
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(WorkspaceError::policy_violation(format!(
            "sanitize_tree root must be a genuine directory: {}",
            tree_root.display()
        )));
    }

    let canon_root = canonicalize_existing(tree_root)?;
    let mut report = SanitizeReport::default();
    sanitize_dir_rec(&canon_root, &canon_root, &mut report)?;
    Ok(report)
}

fn sanitize_dir_rec(canon_root: &Path, dir: &Path, report: &mut SanitizeReport) -> Result<()> {
    ensure_dir_sanitized_and_accessible(dir, report)?;

    for entry in fs::read_dir(dir)
        .map_err(|err| WorkspaceError::io(format!("failed to read dir {}", dir.display()), &err))?
    {
        let entry =
            entry.map_err(|err| WorkspaceError::io("failed to read directory entry", &err))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|err| {
            WorkspaceError::io(format!("failed to stat {}", path.display()), &err)
        })?;
        let ft = meta.file_type();

        if ft.is_symlink() {
            let safe = symlink_stays_within(canon_root, dir, &path);
            if !safe {
                remove_symlink_entry(&path)?;
                report.stripped_symlinks += 1;
            }
        } else if ft.is_dir() {
            sanitize_dir_rec(canon_root, &path, report)?;
        } else if ft.is_file() {
            strip_setid_bits_on_file(&path, &meta, report)?;
        } else {
            // FIFO, Unix domain socket, char/block device, or unknown special entry.
            fs::remove_file(&path).map_err(|err| {
                WorkspaceError::io(
                    format!("failed to remove special file {}", path.display()),
                    &err,
                )
            })?;
            report.stripped_special_files += 1;
        }
    }

    Ok(())
}

fn symlink_stays_within(canon_root: &Path, parent_dir: &Path, link_path: &Path) -> bool {
    let Ok(target) = fs::read_link(link_path) else {
        return false;
    };
    let candidate = if target.is_absolute() {
        target
    } else {
        parent_dir.join(target)
    };
    reject_symlink_escape(canon_root, &candidate).is_ok()
}

fn remove_symlink_entry(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => fs::remove_dir(path).map_err(|err| {
            WorkspaceError::io(format!("failed to remove symlink {}", path.display()), &err)
        }),
        #[cfg(not(windows))]
        Err(err) => Err(WorkspaceError::io(
            format!("failed to remove symlink {}", path.display()),
            &err,
        )),
    }
}

#[cfg(unix)]
fn ensure_dir_sanitized_and_accessible(dir: &Path, report: &mut SanitizeReport) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let meta = fs::symlink_metadata(dir)
        .map_err(|err| WorkspaceError::io(format!("failed to stat dir {}", dir.display()), &err))?;
    let mode = meta.permissions().mode();
    let has_setid = (mode & 0o6000) != 0;
    let needs_rwx = (mode & 0o700) != 0o700;
    if has_setid || needs_rwx {
        let new_mode = (mode & !0o6000) | 0o700;
        fs::set_permissions(dir, fs::Permissions::from_mode(new_mode)).map_err(|err| {
            WorkspaceError::io(
                format!("failed to sanitize dir permissions {}", dir.display()),
                &err,
            )
        })?;
        if has_setid {
            report.stripped_mode_bits += 1;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_dir_sanitized_and_accessible(_dir: &Path, _report: &mut SanitizeReport) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn strip_setid_bits_on_file(
    path: &Path,
    meta: &fs::Metadata,
    report: &mut SanitizeReport,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = meta.permissions().mode();
    if (mode & 0o6000) != 0 {
        let new_mode = mode & !0o6000;
        fs::set_permissions(path, fs::Permissions::from_mode(new_mode)).map_err(|err| {
            WorkspaceError::io(
                format!("failed to strip setid bits on {}", path.display()),
                &err,
            )
        })?;
        report.stripped_mode_bits += 1;
    }
    Ok(())
}

#[cfg(not(unix))]
fn strip_setid_bits_on_file(
    _path: &Path,
    _meta: &fs::Metadata,
    _report: &mut SanitizeReport,
) -> Result<()> {
    Ok(())
}

fn remove_existing_target(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                remove_symlink_entry(path)
            } else {
                remove_tree_force(path).map_err(|err| {
                    WorkspaceError::io(format!("failed to remove {}", path.display()), &err)
                })
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(WorkspaceError::io(
            format!("failed to inspect {}", path.display()),
            &err,
        )),
    }
}

fn validate_seed_dirs(raw_dirs: &[String]) -> Result<Vec<PathBuf>> {
    let mut unique = BTreeSet::new();
    for raw in raw_dirs {
        let rel = validate_seed_relative_path(raw, "seed_dir")?;
        unique.insert(rel);
    }
    Ok(unique.into_iter().collect())
}

fn validate_lockfiles(raw_files: &[String]) -> Result<Vec<PathBuf>> {
    let mut unique = BTreeSet::new();
    for raw in raw_files {
        let rel = validate_seed_relative_path(raw, "lockfile")?;
        unique.insert(rel);
    }
    Ok(unique.into_iter().collect())
}

fn validate_seed_relative_path(raw: &str, label: &str) -> Result<PathBuf> {
    let rel = validate_relative_subpath(Path::new(raw))?;
    if matches!(rel.components().next(), Some(Component::Normal(first)) if first == ".git") {
        return Err(WorkspaceError::policy_violation(format!(
            "{label} cannot target .git: {raw}"
        )));
    }
    Ok(rel)
}

fn validate_seed_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > 128 {
        return Err(WorkspaceError::invalid_config(
            "seed key must be between 1 and 128 characters",
        ));
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(WorkspaceError::invalid_config(format!(
            "seed key contains invalid characters: {key}"
        )));
    }
    Ok(())
}

fn sanitize_key_prefix(prefix: &str) -> String {
    prefix
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn normalize_rel_for_hash(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::WorkspaceErrorCode;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cadre-cow-test-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn compute_seed_key_is_deterministic_and_sensitive_to_changes() {
        let root = temp_dir("hash");
        fs::write(root.join("package-lock.json"), "{\"lockfileVersion\":3}\n").unwrap();

        let cfg = SeedConfig {
            cache_dir: root.join("cache"),
            lockfiles: vec!["package-lock.json".to_string()],
            seed_dirs: vec!["node_modules".to_string()],
            key_prefix: Some("node22".to_string()),
        };

        let k1 = compute_seed_key(&root, &cfg).unwrap().unwrap();
        let k2 = compute_seed_key(&root, &cfg).unwrap().unwrap();
        assert_eq!(k1, k2);
        assert!(k1.starts_with("node22-"));

        // Modifying lockfile changes key.
        fs::write(root.join("package-lock.json"), "{\"lockfileVersion\":4}\n").unwrap();
        let k3 = compute_seed_key(&root, &cfg).unwrap().unwrap();
        assert_ne!(k1, k3);

        // Rejects path escapes and .git targets.
        let bad = SeedConfig {
            cache_dir: root.join("cache"),
            lockfiles: vec!["../secret".to_string()],
            seed_dirs: vec!["node_modules".to_string()],
            key_prefix: None,
        };
        assert_eq!(
            compute_seed_key(&root, &bad).unwrap_err().code,
            WorkspaceErrorCode::PolicyViolation
        );

        let bad_git = SeedConfig {
            cache_dir: root.join("cache"),
            lockfiles: vec!["package-lock.json".to_string()],
            seed_dirs: vec![".git/hooks".to_string()],
            key_prefix: None,
        };
        assert_eq!(
            compute_seed_key(&root, &bad_git).unwrap_err().code,
            WorkspaceErrorCode::PolicyViolation
        );

        let _ = remove_tree_force(&root);
    }

    #[tokio::test]
    async fn seed_cache_promote_and_hydrate_preserves_copy_on_write_independence() {
        let base = temp_dir("promote");
        let ws1 = base.join("ws1");
        let ws2 = base.join("ws2");
        let cache_dir = base.join("cache");
        fs::create_dir_all(ws1.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(&ws2).unwrap();

        fs::write(ws1.join("Cargo.lock"), "version = 3\n").unwrap();
        fs::write(ws2.join("Cargo.lock"), "version = 3\n").unwrap();
        fs::write(ws1.join("node_modules/pkg/index.js"), "console.log(1);\n").unwrap();

        let cache = SeedCache::new(SeedConfig {
            cache_dir: cache_dir.clone(),
            lockfiles: vec!["Cargo.lock".to_string()],
            seed_dirs: vec!["node_modules".to_string()],
            key_prefix: None,
        });

        let key = cache.compute_key(&ws1).unwrap().unwrap();

        // Miss before promotion.
        let miss = cache.hydrate(&ws2, &key, false, None).await.unwrap();
        assert!(!miss.hit);

        // Promote from ws1.
        assert!(cache.promote(&ws1, &key, None).await.unwrap());
        // Second promote for same key is a no-op.
        assert!(!cache.promote(&ws1, &key, None).await.unwrap());

        // Hydrate into ws2.
        let hit = cache.hydrate(&ws2, &key, false, None).await.unwrap();
        assert!(hit.hit);
        #[cfg(target_os = "macos")]
        assert_eq!(hit.method, Some(CloneMethod::ApfsClonefile));

        // Mutating ws2's hydrated file must not affect ws1 or cache (true CoW independence).
        let ws2_file = ws2.join("node_modules/pkg/index.js");
        fs::write(&ws2_file, "mutated\n").unwrap();
        assert_eq!(
            fs::read_to_string(ws1.join("node_modules/pkg/index.js")).unwrap(),
            "console.log(1);\n"
        );
        assert_eq!(
            fs::read_to_string(
                cache_dir
                    .join("entries")
                    .join(&key)
                    .join("node_modules/pkg/index.js")
            )
            .unwrap(),
            "console.log(1);\n"
        );

        let removed = cache.prune_all(None).await.unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!cache_dir.join("entries").join(&key).exists());

        let _ = remove_tree_force(&base);
    }

    #[cfg(unix)]
    #[test]
    fn sanitize_tree_strips_escaping_symlinks_special_files_and_setid_bits() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = temp_dir("sanitize");
        let tree = base.join("tree");
        let outside = base.join("outside.txt");
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::create_dir_all(tree.join("pkg")).unwrap();
        fs::write(&outside, "secret").unwrap();

        let target_file = tree.join("pkg/tool");
        fs::write(&target_file, "#!/bin/sh\n").unwrap();
        // Set setuid + setgid bits (0o6755) on file.
        fs::set_permissions(&target_file, fs::Permissions::from_mode(0o6755)).unwrap();

        // Safe internal symlink (must be kept).
        let internal_link = tree.join("bin/tool");
        symlink("../pkg/tool", &internal_link).unwrap();

        // Escaping relative symlink (must be stripped).
        let escape_rel = tree.join("bin/escape_rel");
        symlink("../../outside.txt", &escape_rel).unwrap();

        // Escaping absolute symlink (must be stripped).
        let escape_abs = tree.join("bin/escape_abs");
        symlink(&outside, &escape_abs).unwrap();

        // Named FIFO (special file — must be stripped).
        let fifo_path = tree.join("bin/pipe");
        let fifo_c = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_c` is a valid NUL-terminated path.
        let mkfifo_rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(mkfifo_rc, 0, "mkfifo should succeed");

        let report = sanitize_tree(&tree).unwrap();
        assert_eq!(report.stripped_symlinks, 2);
        assert_eq!(report.stripped_special_files, 1);
        assert!(report.stripped_mode_bits >= 1);

        // Internal symlink preserved; unsafe entries removed.
        assert!(fs::symlink_metadata(&internal_link).is_ok());
        assert!(fs::symlink_metadata(&escape_rel).is_err());
        assert!(fs::symlink_metadata(&escape_abs).is_err());
        assert!(fs::symlink_metadata(&fifo_path).is_err());

        // Setuid/setgid bits removed while keeping normal mode bits (0o755).
        let new_mode = fs::symlink_metadata(&target_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(new_mode, 0o755);

        let _ = remove_tree_force(&base);
    }
}
