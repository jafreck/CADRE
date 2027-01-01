//! Unified filesystem policy (`FsPolicy`) validation and canonical resolution (`ResolvedFsPolicy`).

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::SandboxError;
use crate::types::ScratchFile;

/// Minimal baseline OS read-only roots required for dynamically linked binaries.
///
/// Toolchain-specific paths (Xcode/CLT SDKs, `~/.cargo`, `~/.rustup`, Node/npm
/// prefixes) are intentionally excluded and must be opted into via `ToolchainPreset`.
pub const SYSTEM_READ_ROOTS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt/homebrew",
    "/nix/store",
    "/etc/ssl",
    "/etc/alternatives",
    "/etc/hosts",
    "/etc/localtime",
    "/etc/resolv.conf",
    "/etc/ld.so.cache",
    "/etc/nsswitch.conf",
    "/etc/passwd",
    "/etc/group",
    "/System",
    "/Library/Apple/System/Library/PrivateFrameworks",
    "/dev/null",
    "/dev/urandom",
    "/dev/random",
    "/dev/zero",
];

/// A single filesystem access rule in an [`FsPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FsRule {
    /// Strictly read-only root (auto-readable; must not overlap any writable root).
    ReadOnly(PathBuf),
    /// Explicitly writable directory root.
    ReadWrite(PathBuf),
    /// Strictly non-writable root (not auto-readable; must not overlap any writable root).
    DenyWrite {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Parent container write-denied by default while allowing specific child writable roots.
    /// No writable root may equal or contain this path.
    DefaultDenyParent(PathBuf),
}

/// Unified, composable filesystem policy normalized once into [`ResolvedFsPolicy`].
#[must_use]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsPolicy {
    pub rules: Vec<FsRule>,
}

impl FsPolicy {
    /// Create an empty filesystem policy.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a read-only rule.
    pub fn read_only(mut self, path: impl Into<PathBuf>) -> Self {
        self.rules.push(FsRule::ReadOnly(path.into()));
        self
    }

    /// Add a read-write rule.
    pub fn read_write(mut self, path: impl Into<PathBuf>) -> Self {
        self.rules.push(FsRule::ReadWrite(path.into()));
        self
    }

    /// Add an unlabeled deny-write rule.
    pub fn deny_write(mut self, path: impl Into<PathBuf>) -> Self {
        self.rules.push(FsRule::DenyWrite {
            path: path.into(),
            label: None,
        });
        self
    }

    /// Add a labeled deny-write rule for clearer diagnostics.
    pub fn deny_write_labeled(
        mut self,
        path: impl Into<PathBuf>,
        label: impl Into<String>,
    ) -> Self {
        self.rules.push(FsRule::DenyWrite {
            path: path.into(),
            label: Some(label.into()),
        });
        self
    }

    /// Add a default-deny parent container rule.
    pub fn default_deny_parent(mut self, path: impl Into<PathBuf>) -> Self {
        self.rules.push(FsRule::DefaultDenyParent(path.into()));
        self
    }

    /// Append all rules from `other` onto this policy.
    pub fn merge(mut self, other: &Self) -> Self {
        self.rules.extend(other.rules.iter().cloned());
        self
    }
}

/// Normalized, canonical filesystem policy consumed uniformly by all drivers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFsPolicy {
    /// All canonical + lexical read-only roots (system roots + explicit + executable + cwd).
    pub read_roots: Vec<PathBuf>,
    /// Explicit user/policy read-only roots (excluding baseline OS roots).
    pub explicit_read_roots: Vec<PathBuf>,
    /// Expanded canonical writable directories (requested writable + invocation scratch).
    pub writable_dirs: Vec<PathBuf>,
    /// Resolved user-requested writable roots (excluding invocation scratch).
    pub requested_writable: Vec<PathBuf>,
    /// Nested read-only overlay paths inside writable trees (e.g. `.git` markers).
    pub read_only_paths: Vec<PathBuf>,
    /// Expanded canonical strict deny-write roots (`DenyWrite` + `ReadOnly`).
    pub strict_deny_write_roots: Vec<PathBuf>,
    /// Expanded canonical default-deny parent container roots.
    pub default_deny_parent_roots: Vec<PathBuf>,
}

/// Whether the current platform uses case-insensitive path matching.
pub const fn platform_case_insensitive() -> bool {
    cfg!(any(target_os = "macos", windows))
}

/// Strip the Windows `\\?\` or `\\?\UNC\` extended-length verbatim prefix from a path string.
///
/// Turns `\\?\UNC\server\share` into `\\server\share` and `\\?\C:\foo` into `C:\foo`.
pub(crate) fn strip_verbatim_prefix_str(raw: &str) -> Cow<'_, str> {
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

/// Strip the Windows `\\?\` or `\\?\UNC\` extended-length verbatim prefix if present.
pub(crate) fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    match strip_verbatim_prefix_str(&raw) {
        Cow::Borrowed(s) if s.len() == raw.len() => path,
        stripped => PathBuf::from(stripped.into_owned()),
    }
}

/// Lexically normalize `path` to an absolute path without requiring it to exist on disk.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let input = strip_verbatim_prefix(path.to_path_buf());
    let joined = if input.is_absolute() {
        input
    } else if let Ok(cwd) = std::env::current_dir() {
        strip_verbatim_prefix(cwd).join(input)
    } else {
        input
    };

    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Pop normal component if present, never popping past root/prefix.
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        strip_verbatim_prefix(out)
    }
}

/// Returns true iff `path` is a filesystem root (e.g., `/` or `C:\`).
pub fn is_filesystem_root(path: &Path) -> bool {
    path.parent().is_none()
}

fn normalized_components(path: &Path, case_insensitive: bool) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            Component::RootDir => Some("/".to_owned()),
            Component::Prefix(p) => {
                let s = p.as_os_str().to_string_lossy();
                Some(if case_insensitive {
                    s.to_ascii_lowercase()
                } else {
                    s.into_owned()
                })
            }
            Component::ParentDir => Some("..".to_owned()),
            Component::Normal(s) => {
                let s = s.to_string_lossy();
                Some(if case_insensitive {
                    s.to_ascii_lowercase()
                } else {
                    s.into_owned()
                })
            }
        })
        .collect()
}

/// Returns true iff `candidate` equals or lies inside `root` using explicit case sensitivity.
pub fn is_path_inside_with_case(root: &Path, candidate: &Path, case_insensitive: bool) -> bool {
    let root_parts = normalized_components(root, case_insensitive);
    let cand_parts = normalized_components(candidate, case_insensitive);
    if root_parts.is_empty() || cand_parts.len() < root_parts.len() {
        return false;
    }
    cand_parts[..root_parts.len()] == root_parts[..]
}

/// Returns true iff `candidate` equals or lies inside `root` using host OS case rules.
pub fn is_path_inside(root: &Path, candidate: &Path) -> bool {
    is_path_inside_with_case(root, candidate, platform_case_insensitive())
}

/// Returns true iff `candidate` lies strictly inside `root` (never equal to `root`)
/// using explicit case sensitivity.
pub fn is_strictly_inside_with_case(root: &Path, candidate: &Path, case_insensitive: bool) -> bool {
    let root_parts = normalized_components(root, case_insensitive);
    let cand_parts = normalized_components(candidate, case_insensitive);
    if root_parts.is_empty() || cand_parts.len() <= root_parts.len() {
        return false;
    }
    cand_parts[..root_parts.len()] == root_parts[..]
}

/// Returns true iff `candidate` lies strictly inside `root` using host OS case rules.
pub fn is_strictly_inside(root: &Path, candidate: &Path) -> bool {
    is_strictly_inside_with_case(root, candidate, platform_case_insensitive())
}

/// Returns true iff `left` and `right` overlap (either contains or equals the other).
pub fn paths_overlap_with_case(left: &Path, right: &Path, case_insensitive: bool) -> bool {
    is_path_inside_with_case(left, right, case_insensitive)
        || is_path_inside_with_case(right, left, case_insensitive)
}

/// Returns true iff `left` and `right` overlap using host OS case rules.
pub fn paths_overlap(left: &Path, right: &Path) -> bool {
    paths_overlap_with_case(left, right, platform_case_insensitive())
}

/// Resolve both lexical and canonical variants of `target`, supporting non-existent tails.
pub fn resolve_canonical_maybe_missing(target: &Path) -> Vec<PathBuf> {
    let abs = normalize_lexical(target);
    let mut variants = Vec::with_capacity(2);
    variants.push(abs.clone());

    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = abs.as_path();
    loop {
        if let Ok(real) = fs::canonicalize(current) {
            let mut combined = strip_verbatim_prefix(real);
            for part in tail.iter().rev() {
                combined.push(part);
            }
            if !variants.contains(&combined) {
                variants.push(combined);
            }
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        if let Some(name) = current.file_name() {
            tail.push(name.to_os_string());
        }
        current = parent;
    }
    variants
}

/// Expand each directory into all lexical + canonical variants (deduplicated, preserving order).
pub fn expand_canonical_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        for variant in resolve_canonical_maybe_missing(dir) {
            if seen.insert(variant.clone()) {
                out.push(variant);
            }
        }
    }
    out
}

/// Resolve existing absolute paths along with their canonical realpaths, rejecting
/// filesystem roots and sorting by path string length ascending.
pub fn resolve_with_canonical(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut set = BTreeSet::new();
    for p in paths {
        if p.as_os_str().is_empty() || !p.is_absolute() {
            continue;
        }
        let abs = normalize_lexical(p);
        let Ok(real) = fs::canonicalize(&abs) else {
            continue;
        };
        let real = strip_verbatim_prefix(real);
        if is_filesystem_root(&real) || is_filesystem_root(&abs) {
            continue;
        }
        set.insert(abs);
        set.insert(real);
    }
    let mut out: Vec<PathBuf> = set.into_iter().collect();
    out.sort_by(|a, b| {
        a.as_os_str()
            .len()
            .cmp(&b.as_os_str().len())
            .then_with(|| a.cmp(b))
    });
    out
}

/// Collect canonical variants of any `.git` directory or worktree marker file inside writable roots.
pub fn collect_git_marker_read_only_paths(requested_writable: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for dir in requested_writable {
        let dot_git = dir.join(".git");
        if fs::symlink_metadata(&dot_git).is_ok() {
            for variant in resolve_canonical_maybe_missing(&dot_git) {
                if seen.insert(variant.clone()) {
                    out.push(variant);
                }
            }
        }
    }
    out
}

/// Validate scratch file relative paths so none can escape scratch `HOME`.
pub fn validate_scratch_files(
    files: &[ScratchFile],
) -> Result<Vec<(PathBuf, String)>, SandboxError> {
    let mut out = Vec::with_capacity(files.len());
    for file in files {
        let rel = file.relative_path.as_str();
        let has_windows_drive =
            rel.len() >= 2 && rel.as_bytes()[0].is_ascii_alphabetic() && rel.as_bytes()[1] == b':';
        if rel.is_empty()
            || rel.contains('\0')
            || Path::new(rel).is_absolute()
            || rel.starts_with('\\')
            || rel.starts_with('/')
            || has_windows_drive
            || rel.split(['/', '\\']).any(|seg| seg == "..")
        {
            return Err(SandboxError::PolicyDenied(format!(
                "Invalid scratch_files path: {rel}"
            )));
        }

        let mut cleaned = PathBuf::new();
        for seg in rel
            .split(['/', '\\'])
            .filter(|s| !s.is_empty() && *s != ".")
        {
            cleaned.push(seg);
        }
        if cleaned.as_os_str().is_empty() {
            return Err(SandboxError::PolicyDenied(format!(
                "scratch_files path escapes or equals scratch HOME: {rel}"
            )));
        }
        out.push((cleaned, file.content.clone()));
    }
    Ok(out)
}

/// Validate an optional `AF_UNIX` socket directory: must exist, be a directory,
/// and reside strictly inside a requested writable root.
pub fn validate_unix_socket_dir(
    unix_socket_dir: Option<&Path>,
    requested_writable: &[PathBuf],
) -> Result<Option<PathBuf>, SandboxError> {
    let Some(dir) = unix_socket_dir else {
        return Ok(None);
    };
    let requested = normalize_lexical(dir);
    let canonical = fs::canonicalize(&requested)
        .map(strip_verbatim_prefix)
        .map_err(|_| {
            SandboxError::PolicyDenied(format!(
                "Unix socket directory does not exist: {}",
                requested.display()
            ))
        })?;
    let meta = fs::metadata(&canonical).map_err(|_| {
        SandboxError::PolicyDenied(format!(
            "Unix socket directory cannot be inspected: {}",
            requested.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(SandboxError::PolicyDenied(format!(
            "Unix socket path is not a directory: {}",
            requested.display()
        )));
    }

    let writable_variants = expand_canonical_dirs(requested_writable);
    let allowed = writable_variants
        .iter()
        .any(|root| is_strictly_inside(root, &canonical));
    if !allowed {
        return Err(SandboxError::PolicyDenied(format!(
            "Unix socket directory {} must be strictly inside a writable root",
            requested.display()
        )));
    }
    Ok(Some(canonical))
}

/// Resolve an executable command name or path to its canonical realpath using `path_dirs`.
pub fn resolve_executable_realpath(command: &str, path_dirs: &[PathBuf]) -> Option<PathBuf> {
    if command.is_empty() {
        return None;
    }
    let cmd_path = Path::new(command);
    let exts: Vec<String> = if cfg!(windows) && cmd_path.extension().is_none() {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };

    let bases: Vec<PathBuf> = if cmd_path.is_absolute() {
        vec![cmd_path.to_path_buf()]
    } else {
        path_dirs
            .iter()
            .filter(|d| d.is_absolute())
            .map(|d| d.join(command))
            .collect()
    };

    for base in bases {
        for ext in &exts {
            let candidate = if ext.is_empty() {
                base.clone()
            } else {
                PathBuf::from(format!("{}{ext}", base.display()))
            };
            if is_executable_file(&candidate)
                && let Ok(real) = fs::canonicalize(&candidate)
            {
                return Some(strip_verbatim_prefix(real));
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn assert_writable_roots_safe(
    requested_writable: &[PathBuf],
    strict_variants: &[(PathBuf, Option<String>)],
    parent_variants: &[PathBuf],
    case_insensitive: bool,
) -> Result<(), SandboxError> {
    for root in requested_writable {
        let variants = resolve_canonical_maybe_missing(root);
        for candidate in &variants {
            if is_filesystem_root(candidate) {
                return Err(SandboxError::PolicyDenied(format!(
                    "Writable root {} must not be a filesystem root",
                    root.display()
                )));
            }
            for (forbidden, label) in strict_variants {
                if paths_overlap_with_case(candidate, forbidden, case_insensitive) {
                    let detail = match label {
                        Some(lbl) => format!("{lbl} ({})", forbidden.display()),
                        None => forbidden.display().to_string(),
                    };
                    return Err(SandboxError::PolicyDenied(format!(
                        "Writable root {} overlaps protected root {detail}",
                        root.display()
                    )));
                }
            }
            for parent in parent_variants {
                if is_path_inside_with_case(candidate, parent, case_insensitive) {
                    return Err(SandboxError::PolicyDenied(format!(
                        "Writable root {} must not equal or contain protected parent root {}",
                        root.display(),
                        parent.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Inputs required to normalize a policy for a single confined invocation.
#[derive(Debug)]
pub struct PolicyResolveInput<'a> {
    pub policy: &'a FsPolicy,
    pub cwd: &'a Path,
    pub requested_writable: &'a [PathBuf],
    pub requested_readable: &'a [PathBuf],
    pub extra_read_roots: &'a [PathBuf],
    pub scratch_dir: Option<&'a Path>,
    pub include_system_reads: bool,
}

impl ResolvedFsPolicy {
    /// Validate and normalize an [`FsPolicy`] + per-invocation roots into a [`ResolvedFsPolicy`].
    pub fn resolve(input: &PolicyResolveInput<'_>) -> Result<Self, SandboxError> {
        Self::resolve_with_case(input, platform_case_insensitive())
    }

    /// Normalize with an explicit case-sensitivity flag (useful for cross-platform unit tests).
    pub fn resolve_with_case(
        input: &PolicyResolveInput<'_>,
        case_insensitive: bool,
    ) -> Result<Self, SandboxError> {
        let mut policy_read_only: Vec<PathBuf> = Vec::new();
        let mut policy_writable: Vec<PathBuf> = Vec::new();
        let mut strict_entries: Vec<(PathBuf, Option<String>)> = Vec::new();
        let mut default_deny_parents: Vec<PathBuf> = Vec::new();

        for rule in &input.policy.rules {
            match rule {
                FsRule::ReadOnly(p) if !p.as_os_str().is_empty() => {
                    let norm = normalize_lexical(p);
                    policy_read_only.push(norm.clone());
                    strict_entries.push((norm, None));
                }
                FsRule::ReadWrite(p) if !p.as_os_str().is_empty() => {
                    policy_writable.push(normalize_lexical(p));
                }
                FsRule::DenyWrite { path, label } if !path.as_os_str().is_empty() => {
                    strict_entries.push((normalize_lexical(path), label.clone()));
                }
                FsRule::DefaultDenyParent(p) if !p.as_os_str().is_empty() => {
                    default_deny_parents.push(normalize_lexical(p));
                }
                _ => {}
            }
        }

        // Combine policy-level ReadWrite rules with per-invocation requested_writable.
        let mut requested_writable: Vec<PathBuf> = Vec::new();
        let mut seen_req_writable = BTreeSet::new();
        for p in input.requested_writable.iter().chain(&policy_writable) {
            let norm = normalize_lexical(p);
            if seen_req_writable.insert(norm.clone()) {
                requested_writable.push(norm);
            }
        }

        // Expand strict protected variants and parent deny variants.
        let mut strict_variants: Vec<(PathBuf, Option<String>)> = Vec::new();
        let mut strict_deny_set = BTreeSet::new();
        for (path, label) in &strict_entries {
            for variant in resolve_canonical_maybe_missing(path) {
                strict_deny_set.insert(variant.clone());
                strict_variants.push((variant, label.clone()));
            }
        }

        let mut parent_variants: Vec<PathBuf> = Vec::new();
        let mut parent_set = BTreeSet::new();
        for parent in &default_deny_parents {
            for variant in resolve_canonical_maybe_missing(parent) {
                if parent_set.insert(variant.clone()) {
                    parent_variants.push(variant);
                }
            }
        }

        assert_writable_roots_safe(
            &requested_writable,
            &strict_variants,
            &parent_variants,
            case_insensitive,
        )?;

        let mut all_writable_inputs = requested_writable.clone();
        if let Some(scratch) = input.scratch_dir {
            all_writable_inputs.push(normalize_lexical(scratch));
        }
        let writable_dirs = expand_canonical_dirs(&all_writable_inputs);
        let read_only_paths = collect_git_marker_read_only_paths(&requested_writable);

        let mut explicit_read_inputs = Vec::new();
        explicit_read_inputs.extend(policy_read_only);
        explicit_read_inputs.extend(
            input
                .requested_readable
                .iter()
                .map(|p| normalize_lexical(p)),
        );
        let explicit_read_roots = resolve_with_canonical(&explicit_read_inputs);

        let mut read_inputs = Vec::new();
        if input.include_system_reads {
            read_inputs.extend(SYSTEM_READ_ROOTS.iter().map(PathBuf::from));
        }
        read_inputs.extend(input.extra_read_roots.iter().map(|p| normalize_lexical(p)));
        read_inputs.extend(explicit_read_roots.iter().cloned());
        read_inputs.extend(requested_writable.iter().cloned());
        read_inputs.push(normalize_lexical(input.cwd));
        let read_roots = resolve_with_canonical(&read_inputs);

        Ok(Self {
            read_roots,
            explicit_read_roots,
            writable_dirs,
            requested_writable,
            read_only_paths,
            strict_deny_write_roots: strict_deny_set.into_iter().collect(),
            default_deny_parent_roots: parent_variants,
        })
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
    fn rejects_filesystem_root_as_writable_and_skips_root_in_read_grants() {
        let dir = make_temp_dir("cadre-pol-root");
        let policy = FsPolicy::new();
        let err = ResolvedFsPolicy::resolve(&PolicyResolveInput {
            policy: &policy,
            cwd: &dir,
            requested_writable: &[PathBuf::from("/")],
            requested_readable: &[],
            extra_read_roots: &[],
            scratch_dir: None,
            include_system_reads: false,
        })
        .unwrap_err();
        assert_eq!(err.code(), "SANDBOX_POLICY_DENIED");

        let reads = resolve_with_canonical(&[PathBuf::from("/"), dir.clone()]);
        let canon_dir = strip_verbatim_prefix(fs::canonicalize(&dir).unwrap());
        assert!(!reads.iter().any(|p| is_filesystem_root(p)));
        assert!(reads.iter().any(|p| p == &dir || p == &canon_dir));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_case_insensitive_overlap_and_parent_container_rules() {
        let policy = FsPolicy::new()
            .deny_write_labeled("/Users/Dev/.ssh", "SSH keys")
            .read_only("/Users/Dev/ReadOnly")
            .default_deny_parent("/Users/Dev/Project");

        // Case-insensitive overlap with labeled deny root
        let err = ResolvedFsPolicy::resolve_with_case(
            &PolicyResolveInput {
                policy: &policy,
                cwd: Path::new("/users/dev/.ssh/sub"),
                requested_writable: &[PathBuf::from("/users/dev/.ssh/sub")],
                requested_readable: &[],
                extra_read_roots: &[],
                scratch_dir: None,
                include_system_reads: false,
            },
            true,
        )
        .unwrap_err();
        assert_eq!(err.code(), "SANDBOX_POLICY_DENIED");
        assert!(err.to_string().contains("SSH keys"));

        // Case-sensitive mode allows different-cased path on Linux
        let ok = ResolvedFsPolicy::resolve_with_case(
            &PolicyResolveInput {
                policy: &policy,
                cwd: Path::new("/users/dev/.ssh/sub"),
                requested_writable: &[PathBuf::from("/users/dev/.ssh/sub")],
                requested_readable: &[],
                extra_read_roots: &[],
                scratch_dir: None,
                include_system_reads: false,
            },
            false,
        );
        assert!(ok.is_ok());

        // Writable root equal to DefaultDenyParent is rejected
        let err_parent = ResolvedFsPolicy::resolve_with_case(
            &PolicyResolveInput {
                policy: &policy,
                cwd: Path::new("/Users/Dev/Project"),
                requested_writable: &[PathBuf::from("/Users/Dev/Project")],
                requested_readable: &[],
                extra_read_roots: &[],
                scratch_dir: None,
                include_system_reads: false,
            },
            true,
        )
        .unwrap_err();
        assert_eq!(err_parent.code(), "SANDBOX_POLICY_DENIED");

        // Child inside DefaultDenyParent is allowed
        let ok_child = ResolvedFsPolicy::resolve_with_case(
            &PolicyResolveInput {
                policy: &policy,
                cwd: Path::new("/Users/Dev/Project/worktree-1"),
                requested_writable: &[PathBuf::from("/Users/Dev/Project/worktree-1")],
                requested_readable: &[],
                extra_read_roots: &[],
                scratch_dir: None,
                include_system_reads: false,
            },
            true,
        );
        assert!(ok_child.is_ok());
    }

    #[test]
    fn canonical_resolution_handles_missing_tails_and_git_markers() {
        let dir = make_temp_dir("cadre-pol-git");
        let worktree = dir.join("wt");
        fs::create_dir_all(&worktree).unwrap();
        // Worktree .git file marker (not a directory)
        fs::write(worktree.join(".git"), "gitdir: /somewhere/else\n").unwrap();

        let missing_child = worktree.join("future").join("nested");
        let variants = resolve_canonical_maybe_missing(&missing_child);
        let canon_wt = strip_verbatim_prefix(fs::canonicalize(&worktree).unwrap());
        assert!(variants.contains(&canon_wt.join("future").join("nested")));

        let git_ro = collect_git_marker_read_only_paths(std::slice::from_ref(&worktree));
        assert!(git_ro.contains(&canon_wt.join(".git")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_scratch_files_and_unix_socket_dir() {
        let valid = validate_scratch_files(&[
            ScratchFile::new(".config/app/token", "abc"),
            ScratchFile::new("simple.txt", "ok"),
        ])
        .unwrap();
        assert_eq!(valid.len(), 2);

        for bad in [
            "",
            "/etc/passwd",
            "\\windows\\system32",
            "C:\\evil.txt",
            "../escape",
            "a/../../escape",
            "nul\0byte",
            ".",
        ] {
            let err = validate_scratch_files(&[ScratchFile::new(bad, "x")]).unwrap_err();
            assert_eq!(
                err.code(),
                "SANDBOX_POLICY_DENIED",
                "expected rejection for {bad:?}"
            );
        }

        let dir = make_temp_dir("cadre-pol-sock");
        let sock_sub = dir.join("sock");
        fs::create_dir_all(&sock_sub).unwrap();
        // Equal to writable root is rejected
        assert!(validate_unix_socket_dir(Some(&dir), std::slice::from_ref(&dir)).is_err());
        // Strictly inside writable root is accepted
        let resolved = validate_unix_socket_dir(Some(&sock_sub), std::slice::from_ref(&dir))
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved,
            strip_verbatim_prefix(fs::canonicalize(&sock_sub).unwrap())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_inside_does_not_confuse_sibling_prefixes() {
        assert!(is_path_inside_with_case(
            Path::new("/work/repo"),
            Path::new("/work/repo/src"),
            false
        ));
        assert!(!is_path_inside_with_case(
            Path::new("/work/repo"),
            Path::new("/work/repo2/src"),
            false
        ));
        // Strict-inside rejects equal paths even when casing differs in case-insensitive mode.
        assert!(!is_strictly_inside_with_case(
            Path::new("/Work/Repo"),
            Path::new("/work/repo"),
            true
        ));
        assert!(is_strictly_inside_with_case(
            Path::new("/Work/Repo"),
            Path::new("/work/repo/sub"),
            true
        ));
        assert!(!is_strictly_inside_with_case(
            Path::new("/Work/Repo"),
            Path::new("/Work/Repo"),
            false
        ));
        assert!(is_strictly_inside_with_case(
            Path::new("/Work/Repo"),
            Path::new("/Work/Repo/sub"),
            false
        ));
    }

    #[test]
    fn strip_verbatim_prefix_handles_drive_and_unc_paths() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Windows\System32")),
            PathBuf::from(r"C:\Windows\System32")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Program Files\Tool")),
            PathBuf::from(r"C:\Program Files\Tool")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\unc\server\share\file.txt")),
            PathBuf::from(r"\\server\share\file.txt")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"C:\Users\dev\repo")),
            PathBuf::from(r"C:\Users\dev\repo")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from("/usr/local/bin")),
            PathBuf::from("/usr/local/bin")
        );
    }
}
