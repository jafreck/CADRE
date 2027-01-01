use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::error::{Result, SandboxError};
use crate::path::{canonicalize_or_normalize, path_is_within, validate_non_empty_no_nul};
use crate::types::{EnvPolicy, FsPolicy};

/// Canonicalized, deduplicated filesystem policy ready for driver consumption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFsPolicy {
    /// Canonicalized read-only and read-write roots (sorted shallowest-first).
    pub read_roots: Vec<PathBuf>,
    /// Canonicalized writable roots (sorted shallowest-first).
    pub write_roots: Vec<PathBuf>,
    /// Canonicalized deny-write roots overriding enclosing `write_roots` (sorted shallowest-first).
    pub deny_write_roots: Vec<PathBuf>,
}

impl ResolvedFsPolicy {
    /// Validates and resolves an `FsPolicy` plus optional `extra_read_roots`.
    ///
    /// All paths are canonicalized (resolving existing symlinks) or anchored to their
    /// deepest existing canonical ancestor, deduplicated, and sorted shallowest-first so
    /// mount/rule layering is deterministic.
    pub fn resolve(policy: &FsPolicy, extra_read_roots: &[PathBuf]) -> Result<Self> {
        let mut read_set = BTreeSet::new();
        let mut write_set = BTreeSet::new();
        let mut deny_set = BTreeSet::new();

        for raw in &policy.read_roots {
            let resolved = resolve_policy_root(raw, "fs_policy.read_roots")?;
            read_set.insert(resolved);
        }
        for raw in extra_read_roots {
            let resolved = resolve_policy_root(raw, "extra_read_roots")?;
            read_set.insert(resolved);
        }
        for raw in &policy.write_roots {
            let resolved = resolve_policy_root(raw, "fs_policy.write_roots")?;
            read_set.insert(resolved.clone());
            write_set.insert(resolved);
        }
        for raw in &policy.deny_write_roots {
            let resolved = resolve_policy_root(raw, "fs_policy.deny_write_roots")?;
            deny_set.insert(resolved);
        }

        Ok(Self {
            read_roots: sort_by_depth(read_set),
            write_roots: sort_by_depth(write_set),
            deny_write_roots: sort_by_depth(deny_set),
        })
    }

    /// Returns `true` if `path` falls within a writable root and is not blocked by
    /// any enclosing `deny_write_root`.
    pub fn is_write_allowed(&self, path: &Path) -> bool {
        let Ok(resolved) = canonicalize_or_normalize(path) else {
            return false;
        };
        self.is_resolved_write_allowed(&resolved)
    }

    /// Containment check on an already-resolved canonical path.
    pub fn is_resolved_write_allowed(&self, resolved: &Path) -> bool {
        let in_write = self
            .write_roots
            .iter()
            .any(|root| path_is_within(resolved, root));
        in_write && !self.is_resolved_write_denied(resolved)
    }

    /// Returns `true` if `resolved` is equal to or nested within any `deny_write_root`.
    pub fn is_resolved_write_denied(&self, resolved: &Path) -> bool {
        self.deny_write_roots
            .iter()
            .any(|deny| path_is_within(resolved, deny))
    }

    /// Returns `true` if `path` falls within any readable or writable root.
    pub fn is_read_allowed(&self, path: &Path) -> bool {
        let Ok(resolved) = canonicalize_or_normalize(path) else {
            return false;
        };
        self.read_roots
            .iter()
            .any(|root| path_is_within(&resolved, root))
    }

    /// Resolves and validates a requested working directory against this policy and
    /// the invocation scratch root, rejecting symlink escapes outside allowed roots.
    pub fn resolve_cwd(&self, requested: Option<&Path>, scratch_root: &Path) -> Result<PathBuf> {
        let candidate = if let Some(cwd) = requested {
            validate_non_empty_no_nul(cwd, "cwd")?;
            canonicalize_or_normalize(cwd)?
        } else if let Some(first_write) = self.write_roots.first() {
            first_write.clone()
        } else {
            scratch_root.to_path_buf()
        };

        if !candidate.exists() {
            return Err(SandboxError::invalid_path(format!(
                "working directory does not exist: {}",
                candidate.display()
            )));
        }
        if !candidate.is_dir() {
            return Err(SandboxError::invalid_path(format!(
                "working directory is not a directory: {}",
                candidate.display()
            )));
        }

        let in_allowed = path_is_within(&candidate, scratch_root)
            || self
                .read_roots
                .iter()
                .any(|root| path_is_within(&candidate, root));

        if !in_allowed {
            return Err(SandboxError::policy_violation(format!(
                "working directory {} is outside allowed read/write/scratch roots",
                candidate.display()
            )));
        }

        Ok(candidate)
    }
}

fn resolve_policy_root(raw: &Path, label: &str) -> Result<PathBuf> {
    validate_non_empty_no_nul(raw, label)?;
    if !raw.is_absolute() {
        return Err(SandboxError::invalid_path(format!(
            "{label} entry must be an absolute path: {}",
            raw.display()
        )));
    }
    canonicalize_or_normalize(raw)
}

fn sort_by_depth(paths: BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut vec: Vec<PathBuf> = paths.into_iter().collect();
    vec.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    vec
}

/// Builds the final process environment map from `EnvPolicy`, scratch directories,
/// `extra_path`, and per-request overrides.
///
/// Precedence (lowest to highest):
/// 1. Base host environment (`Inherit` minus `remove`, or `Clean` filtered by `pass_through`)
/// 2. Generic scratch variables (`HOME`, `TMPDIR`, `XDG_*`)
/// 3. `EnvPolicy`'s explicit `set` entries
/// 4. `extra_path` prepended onto `PATH`
/// 5. Per-request `request_env` overrides
///
/// Zero hardcoded host variable stripping or allowlists are performed.
pub fn resolve_env(
    policy: &EnvPolicy,
    scratch_env: &BTreeMap<String, String>,
    extra_path: &[PathBuf],
    request_env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    resolve_env_with_host(
        policy,
        std::env::vars(),
        scratch_env,
        extra_path,
        request_env,
    )
}

/// Deterministic helper accepting an explicit host environment iterator (for unit testing).
pub fn resolve_env_with_host(
    policy: &EnvPolicy,
    host_vars: impl IntoIterator<Item = (String, String)>,
    scratch_env: &BTreeMap<String, String>,
    extra_path: &[PathBuf],
    request_env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();

    match policy {
        EnvPolicy::Inherit { remove, set } => {
            for (k, v) in host_vars {
                if !remove.iter().any(|r| env_key_eq(&k, r)) {
                    env.insert(k, v);
                }
            }
            for (k, v) in scratch_env {
                insert_env(&mut env, k, v);
            }
            for (k, v) in set {
                validate_env_entry(k, v)?;
                insert_env(&mut env, k, v);
            }
        }
        EnvPolicy::Clean { pass_through, set } => {
            for (k, v) in host_vars {
                if pass_through.iter().any(|p| env_key_eq(&k, p)) {
                    env.insert(k, v);
                }
            }
            for (k, v) in scratch_env {
                insert_env(&mut env, k, v);
            }
            for (k, v) in set {
                validate_env_entry(k, v)?;
                insert_env(&mut env, k, v);
            }
        }
    }

    if !extra_path.is_empty() {
        let mut entries: Vec<PathBuf> = extra_path.to_vec();
        if let Some(existing) = get_env(&env, "PATH") {
            entries.extend(std::env::split_paths(existing));
        }
        let joined = std::env::join_paths(&entries).map_err(|e| {
            SandboxError::invalid_config(format!("failed to join PATH entries: {e}"))
        })?;
        insert_env(&mut env, "PATH", &joined.to_string_lossy());
    }

    for (k, v) in request_env {
        validate_env_entry(k, v)?;
        insert_env(&mut env, k, v);
    }

    Ok(env)
}

fn validate_env_entry(key: &str, value: &str) -> Result<()> {
    if key.is_empty() || key.contains('=') || key.contains('\0') {
        return Err(SandboxError::invalid_config(format!(
            "invalid environment variable key: {key:?}"
        )));
    }
    if value.contains('\0') {
        return Err(SandboxError::invalid_config(format!(
            "environment variable {key:?} contains an embedded NUL byte"
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn env_key_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[cfg(not(windows))]
fn env_key_eq(a: &str, b: &str) -> bool {
    a == b
}

fn insert_env(map: &mut BTreeMap<String, String>, key: &str, value: &str) {
    if let Some(existing_key) = map.keys().find(|k| env_key_eq(k, key)).cloned() {
        map.remove(&existing_key);
    }
    map.insert(key.to_string(), value.to_string());
}

fn get_env<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    map.iter()
        .find(|(k, _)| env_key_eq(k, key))
        .map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::remove_tree_force;
    use std::fs;
    use uuid::Uuid;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cadre-policy-test-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn deny_write_overrides_enclosing_write_root() {
        let root = temp_dir("deny");
        let protected = root.join(".git");
        fs::create_dir_all(&protected).unwrap();

        let resolved = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![],
                write_roots: vec![root.clone()],
                deny_write_roots: vec![protected.clone()],
            },
            &[],
        )
        .unwrap();

        assert!(resolved.is_write_allowed(&root.join("src/main.rs")));
        assert!(!resolved.is_write_allowed(&protected.join("HEAD")));
        assert!(resolved.is_read_allowed(&protected.join("HEAD")));

        let _ = remove_tree_force(&root);
    }

    #[test]
    fn relative_policy_roots_are_rejected() {
        let err = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![PathBuf::from("relative/path")],
                write_roots: vec![],
                deny_write_roots: vec![],
            },
            &[],
        )
        .unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::InvalidPath);
    }

    #[cfg(unix)]
    #[test]
    fn cwd_symlink_escape_is_rejected() {
        use std::os::unix::fs::symlink;

        let allowed = temp_dir("allowed");
        let outside = temp_dir("outside");
        let scratch = temp_dir("scratch");
        let link = allowed.join("escape");
        symlink(&outside, &link).unwrap();

        let resolved = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![],
                write_roots: vec![allowed.clone()],
                deny_write_roots: vec![],
            },
            &[],
        )
        .unwrap();

        let err = resolved.resolve_cwd(Some(&link), &scratch).unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::PolicyViolation);

        let _ = remove_tree_force(&allowed);
        let _ = remove_tree_force(&outside);
        let _ = remove_tree_force(&scratch);
    }

    #[test]
    fn env_inherit_preserves_all_host_vars_without_hardcoded_stripping() {
        let host = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("VSCODE_IPC_HOOK".to_string(), "/tmp/vscode".to_string()),
            ("HOME".to_string(), "/Users/host".to_string()),
            ("DROP_ME".to_string(), "1".to_string()),
        ];
        let scratch = BTreeMap::from([
            ("HOME".to_string(), "/scratch/home".to_string()),
            ("TMPDIR".to_string(), "/scratch/tmp".to_string()),
        ]);
        let policy = EnvPolicy::Inherit {
            remove: vec!["DROP_ME".to_string()],
            set: BTreeMap::from([("POLICY_VAR".to_string(), "yes".to_string())]),
        };
        let req = BTreeMap::from([("REQ_VAR".to_string(), "42".to_string())]);

        let out = resolve_env_with_host(
            &policy,
            host,
            &scratch,
            &[PathBuf::from("/opt/tools/bin")],
            &req,
        )
        .unwrap();

        assert_eq!(out.get("VSCODE_IPC_HOOK").unwrap(), "/tmp/vscode");
        assert!(!out.contains_key("DROP_ME"));
        assert_eq!(out.get("HOME").unwrap(), "/scratch/home");
        assert_eq!(out.get("TMPDIR").unwrap(), "/scratch/tmp");
        assert_eq!(out.get("POLICY_VAR").unwrap(), "yes");
        assert_eq!(out.get("REQ_VAR").unwrap(), "42");
        assert!(out.get("PATH").unwrap().starts_with("/opt/tools/bin"));
    }

    #[test]
    fn env_clean_forwards_only_explicit_pass_through() {
        let host = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("SECRET".to_string(), "topsecret".to_string()),
            ("KEEP".to_string(), "ok".to_string()),
        ];
        let scratch = BTreeMap::from([("HOME".to_string(), "/scratch/home".to_string())]);
        let policy = EnvPolicy::Clean {
            pass_through: vec!["KEEP".to_string()],
            set: BTreeMap::new(),
        };

        let out = resolve_env_with_host(&policy, host, &scratch, &[], &BTreeMap::new()).unwrap();
        assert_eq!(out.get("KEEP").unwrap(), "ok");
        assert_eq!(out.get("HOME").unwrap(), "/scratch/home");
        assert!(!out.contains_key("SECRET"));
        assert!(!out.contains_key("PATH"));
    }
}
