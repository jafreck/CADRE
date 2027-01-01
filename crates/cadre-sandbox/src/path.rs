//! Reusable canonicalization, lexical normalization, containment, and cleanup helpers.
//!
//! Exported publicly so downstream crates (such as `cadre-workspace`) share one
//! audited path-handling implementation.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::error::{Result, SandboxError};

#[cfg(any(windows, test))]
fn strip_windows_verbatim_str(raw: &str) -> Option<PathBuf> {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        Some(PathBuf::from(format!(r"\\{rest}")))
    } else {
        raw.strip_prefix(r"\\?\").map(PathBuf::from)
    }
}

/// Strips the Windows verbatim path prefix (`\\?\` or `\\?\UNC\`) when present.
/// No-op on Unix platforms.
#[cfg(windows)]
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    strip_windows_verbatim_str(&raw).unwrap_or(path)
}

/// Strips the Windows verbatim path prefix (`\\?\` or `\\?\UNC\`) when present.
/// No-op on Unix platforms.
#[cfg(not(windows))]
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Lexically normalizes a path without touching the filesystem.
///
/// Resolves `.` and `..` segments cleanly while preserving root and Windows prefix
/// components. For relative paths, leading `..` segments that cannot be popped are
/// preserved so information is never silently dropped.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;

    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                } else if !has_root {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(seg) => {
                out.push(seg);
                normal_depth += 1;
            }
        }
    }

    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Rejects empty paths and paths containing embedded NUL bytes.
pub fn validate_non_empty_no_nul(path: &Path, label: &str) -> Result<()> {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return Err(SandboxError::invalid_path(format!(
            "{label} cannot be empty"
        )));
    }
    if raw.to_string_lossy().contains('\0') {
        return Err(SandboxError::invalid_path(format!(
            "{label} contains an embedded NUL byte"
        )));
    }
    Ok(())
}

/// Canonicalizes an existing path and strips any Windows verbatim prefix.
pub fn canonicalize_existing(path: &Path) -> Result<PathBuf> {
    validate_non_empty_no_nul(path, "path")?;
    let canon = fs::canonicalize(path)
        .map_err(|e| SandboxError::io(format!("failed to canonicalize {}", path.display()), &e))?;
    Ok(strip_verbatim_prefix(canon))
}

const MAX_SYMLINK_EXPANSIONS: usize = 40;

/// Canonicalizes a path if it exists, or resolves components left-to-right following
/// symlinks (including dangling symlinks) before handling `..` and non-existent tails.
///
/// Relative inputs are resolved against the current working directory first so the
/// returned path is always absolute. Unlike lexical pre-normalization, `symlink/..`
/// is resolved relative to the symlink's target rather than lexically collapsed.
/// Any Windows verbatim prefix (`\\?\` / `\\?\UNC\`) is stripped on both existing and
/// non-existent paths, and total symlink expansions are capped at `MAX_SYMLINK_EXPANSIONS`.
pub fn canonicalize_or_normalize(path: &Path) -> Result<PathBuf> {
    validate_non_empty_no_nul(path, "path")?;

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| SandboxError::io("failed to read current working directory", &e))?
            .join(path)
    };

    // Fast path: when the full path exists, let the OS resolve every symlink and `..`.
    if let Ok(canon) = fs::canonicalize(&abs) {
        return Ok(strip_verbatim_prefix(canon));
    }

    let stripped_abs = strip_verbatim_prefix(abs);
    let mut expansions = 0usize;
    let resolved = resolve_components_following_symlinks(&stripped_abs, &mut expansions)?;
    Ok(strip_verbatim_prefix(resolved))
}

fn resolve_components_following_symlinks(abs: &Path, expansions: &mut usize) -> Result<PathBuf> {
    let mut current = PathBuf::new();
    let mut normal_depth = 0usize;

    for comp in abs.components() {
        match comp {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    current.pop();
                    normal_depth -= 1;
                    if let Ok(canon) = fs::canonicalize(&current) {
                        current = strip_verbatim_prefix(canon);
                        normal_depth = count_normal_components(&current);
                    }
                }
            }
            Component::Normal(seg) => {
                current.push(seg);
                normal_depth += 1;

                if let Ok(canon) = fs::canonicalize(&current) {
                    current = strip_verbatim_prefix(canon);
                    normal_depth = count_normal_components(&current);
                } else if let Ok(meta) = fs::symlink_metadata(&current)
                    && meta.file_type().is_symlink()
                {
                    *expansions += 1;
                    if *expansions > MAX_SYMLINK_EXPANSIONS {
                        return Err(SandboxError::invalid_path(format!(
                            "too many levels of symbolic links while resolving {}",
                            abs.display()
                        )));
                    }
                    let target = strip_verbatim_prefix(fs::read_link(&current).map_err(|e| {
                        SandboxError::io(
                            format!("failed to read symlink {}", current.display()),
                            &e,
                        )
                    })?);
                    let next_path = if target.is_absolute() {
                        target
                    } else {
                        let parent = current.parent().unwrap_or_else(|| Path::new("/"));
                        parent.join(target)
                    };
                    current = resolve_components_following_symlinks(&next_path, expansions)?;
                    normal_depth = count_normal_components(&current);
                }
            }
        }
    }

    Ok(current)
}

fn count_normal_components(path: &Path) -> usize {
    path.components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count()
}

/// Component-aware containment check: returns `true` iff `path` is equal to `root`
/// or is a descendant of `root`.
///
/// Unlike string prefix checks, `/foo/bar2` is NOT within `/foo/bar`.
pub fn path_is_within(path: &Path, root: &Path) -> bool {
    let mut p_comps = path.components();
    for r_comp in root.components() {
        match p_comps.next() {
            Some(p_comp) if p_comp == r_comp => {}
            _ => return false,
        }
    }
    true
}

/// Validates that `rel` is a safe, non-empty relative path without `..`, root,
/// drive prefix, or embedded NUL bytes.
pub fn validate_relative_subpath(rel: &Path) -> Result<PathBuf> {
    validate_non_empty_no_nul(rel, "relative path")?;
    let mut clean = PathBuf::new();

    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SandboxError::policy_violation(format!(
                    "relative path escapes root via '..': {}",
                    rel.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(SandboxError::policy_violation(format!(
                    "expected relative path, got absolute path: {}",
                    rel.display()
                )));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(SandboxError::invalid_path(
            "relative path must contain at least one path component",
        ));
    }

    Ok(clean)
}

/// Verifies that no existing component along `root/rel` is a symbolic link.
pub fn ensure_no_symlink_components(root: &Path, rel: &Path) -> Result<()> {
    let mut cursor = root.to_path_buf();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cursor.push(seg);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(SandboxError::policy_violation(format!(
                            "symlink component rejected under confined root: {}",
                            cursor.display()
                        )));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => {
                    return Err(SandboxError::io(
                        format!("failed to inspect path {}", cursor.display()),
                        &e,
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Resolves `candidate` and guarantees that its canonical target stays within `root`.
///
/// Rejects both lexical traversal (`..`) and symlink-based escapes out of `root`.
pub fn reject_symlink_escape(root: &Path, candidate: &Path) -> Result<PathBuf> {
    let canon_root = canonicalize_or_normalize(root)?;
    let canon_candidate = canonicalize_or_normalize(candidate)?;
    if !path_is_within(&canon_candidate, &canon_root) {
        return Err(SandboxError::policy_violation(format!(
            "path {} resolves to {} which escapes root {}",
            candidate.display(),
            canon_candidate.display(),
            canon_root.display()
        )));
    }
    Ok(canon_candidate)
}

/// Recursively restores owner write/traverse permissions across a directory tree
/// without following symlinks, so `remove_dir_all` can delete read-only artifacts
/// created by confined processes.
pub fn make_tree_removable(root: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };

    if meta.file_type().is_symlink() {
        return Ok(());
    }

    if meta.is_dir() {
        make_entry_writable(root, true)?;
        let entries = fs::read_dir(root)?;
        for entry in entries {
            let entry = entry?;
            make_tree_removable(&entry.path())?;
        }
    } else {
        make_entry_writable(root, false)?;
    }

    Ok(())
}

/// Restores permissions and forcibly removes a directory tree (ignoring `NotFound`).
pub fn remove_tree_force(root: &Path) -> io::Result<()> {
    if !root.exists() && fs::symlink_metadata(root).is_err() {
        return Ok(());
    }
    let _ = make_tree_removable(root);
    match fs::remove_dir_all(root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn make_entry_writable(path: &Path, is_dir: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let meta = fs::symlink_metadata(path)?;
    let mode = meta.permissions().mode();
    let needed = if is_dir { 0o700 } else { 0o600 };
    if (mode & needed) != needed {
        let mut perms = meta.permissions();
        perms.set_mode(mode | needed);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_entry_writable(path: &Path, _is_dir: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let mut perms = meta.permissions();
    if perms.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cadre-path-test-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn normalize_lexical_handles_dots_and_parents() {
        assert_eq!(
            normalize_lexical(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(
            normalize_lexical(Path::new("/../../a")),
            PathBuf::from("/a")
        );
        assert_eq!(
            normalize_lexical(Path::new("a/b/../../..")),
            PathBuf::from("..")
        );
        assert_eq!(normalize_lexical(Path::new(".")), PathBuf::from("."));
    }

    #[test]
    fn path_is_within_is_component_aware() {
        assert!(path_is_within(Path::new("/foo/bar"), Path::new("/foo/bar")));
        assert!(path_is_within(
            Path::new("/foo/bar/baz"),
            Path::new("/foo/bar")
        ));
        assert!(!path_is_within(
            Path::new("/foo/bar2"),
            Path::new("/foo/bar")
        ));
        assert!(!path_is_within(Path::new("/foo"), Path::new("/foo/bar")));
    }

    #[test]
    fn validate_relative_subpath_rejects_escapes() {
        assert_eq!(
            validate_relative_subpath(Path::new("home/.gitconfig")).unwrap(),
            PathBuf::from("home/.gitconfig")
        );
        assert_eq!(
            validate_relative_subpath(Path::new("./config/app.toml")).unwrap(),
            PathBuf::from("config/app.toml")
        );
        assert!(validate_relative_subpath(Path::new("../escape")).is_err());
        assert!(validate_relative_subpath(Path::new("a/../b")).is_err());
        assert!(validate_relative_subpath(Path::new("/etc/passwd")).is_err());
        assert!(validate_relative_subpath(Path::new("")).is_err());
        assert!(validate_relative_subpath(Path::new(".")).is_err());
    }

    #[test]
    fn canonicalize_or_normalize_handles_nonexistent_tail() {
        let dir = temp_dir("canon");
        let canon_dir = canonicalize_existing(&dir).unwrap();
        let target = dir.join("missing/nested/file.txt");
        let resolved = canonicalize_or_normalize(&target).unwrap();
        assert_eq!(resolved, canon_dir.join("missing/nested/file.txt"));
        let _ = remove_tree_force(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn reject_symlink_escape_blocks_outside_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("root");
        let outside = temp_dir("outside");
        let link = root.join("escape");
        symlink(&outside, &link).unwrap();

        let err = reject_symlink_escape(&root, &link.join("secret.txt")).unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::PolicyViolation);

        assert!(ensure_no_symlink_components(&root, Path::new("escape/secret.txt")).is_err());

        let _ = remove_tree_force(&root);
        let _ = remove_tree_force(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn reject_symlink_escape_blocks_symlink_parent_traversal() {
        use std::os::unix::fs::symlink;

        let container = temp_dir("sym-parent");
        let root = container.join("root");
        let outside = container.join("outside");
        let outside_sub = outside.join("nested");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside_sub).unwrap();

        let existing_outside_file = outside.join("existing.txt");
        fs::write(&existing_outside_file, "secret").unwrap();

        let link = root.join("escape");
        symlink(&outside_sub, &link).unwrap();

        // Existing target reached via `symlink/../existing.txt` must be rejected.
        let err = reject_symlink_escape(&root, &link.join("..").join("existing.txt")).unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::PolicyViolation);

        // Non-existent target reached via `symlink/../new.txt` must ALSO be rejected.
        let err = reject_symlink_escape(&root, &link.join("..").join("new.txt")).unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::PolicyViolation);

        // Dangling symlink traversed via `dangling/../new.txt` must ALSO be rejected.
        let dangling = root.join("dangling");
        symlink(outside.join("does-not-exist"), &dangling).unwrap();
        let err = reject_symlink_escape(&root, &dangling.join("..").join("new.txt")).unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::PolicyViolation);

        // Symlink loop must return an error rather than recursing infinitely.
        let loop_link = root.join("loop");
        symlink(&loop_link, &loop_link).unwrap();
        let err = canonicalize_or_normalize(&loop_link.join("child")).unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::InvalidPath);

        // Normal non-symlink directory `..` staying inside `root` remains allowed.
        let real_sub = root.join("sub");
        fs::create_dir_all(&real_sub).unwrap();
        let ok = reject_symlink_escape(&root, &real_sub.join("..").join("inside.txt")).unwrap();
        assert_eq!(ok, canonicalize_existing(&root).unwrap().join("inside.txt"));

        let _ = remove_tree_force(&container);
    }

    #[cfg(unix)]
    #[test]
    fn make_tree_removable_deletes_readonly_tree() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("ro");
        let sub = root.join("locked");
        fs::create_dir_all(&sub).unwrap();
        let file = sub.join("immutable.txt");
        fs::write(&file, "data").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();

        remove_tree_force(&root).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn strip_windows_verbatim_str_handles_drive_and_unc_paths() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\missing\tail"),
            Some(PathBuf::from(r"C:\missing\tail"))
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\missing"),
            Some(PathBuf::from(r"\\server\share\missing"))
        );
        assert_eq!(strip_windows_verbatim_str(r"C:\normal\path"), None);
    }

    #[cfg(windows)]
    #[test]
    fn canonicalize_or_normalize_strips_verbatim_prefix_on_nonexistent_path() {
        let resolved =
            canonicalize_or_normalize(Path::new(r"\\?\C:\cadre-nonexistent-tail\sub")).unwrap();
        assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
        assert_eq!(resolved, PathBuf::from(r"C:\cadre-nonexistent-tail\sub"));
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_or_normalize_caps_total_symlink_expansions_on_dag() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("sym-dag");
        let canon_root = canonicalize_existing(&root).unwrap();

        // Build a binary symlink DAG of depth 7 (well below MAX_SYMLINK_EXPANSIONS = 40):
        // s6 -> missing (1 expansion)
        // s5 -> s6/../s6 (3 expansions)
        // s4 -> s5/../s5 (7 expansions)
        // s3 -> s4/../s4 (15 expansions)
        // s2 -> s3/../s3 (31 expansions <= 40: succeeds)
        // s1 -> s2/../s2 (63 expansions > 40: rejected)
        // s0 -> s1/../s1 (127 expansions > 40: rejected)
        symlink("missing", root.join("s6")).unwrap();
        for i in (0..6).rev() {
            let next = format!("s{}/../s{}", i + 1, i + 1);
            symlink(&next, root.join(format!("s{i}"))).unwrap();
        }

        let under_limit = canonicalize_or_normalize(&root.join("s2")).unwrap();
        assert_eq!(under_limit, canon_root.join("missing"));

        let err_s1 = canonicalize_or_normalize(&root.join("s1")).unwrap_err();
        assert_eq!(err_s1.code, crate::error::SandboxErrorCode::InvalidPath);

        let err_s0 = canonicalize_or_normalize(&root.join("s0")).unwrap_err();
        assert_eq!(err_s0.code, crate::error::SandboxErrorCode::InvalidPath);

        let _ = remove_tree_force(&root);
    }
}
