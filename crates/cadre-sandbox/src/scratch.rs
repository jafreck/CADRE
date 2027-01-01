//! Per-invocation scratch directory isolation, `0o600` scratch file seeding,
//! recursive permission restoration (`make_tree_removable`), and RAII cleanup.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::error::SandboxError;

/// Directory paths allocated for a single confined invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationScratch {
    pub invocation_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub home_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cargo_home_dir: PathBuf,
}

/// RAII guard owning an [`InvocationScratch`] tree that removes it on drop.
#[derive(Debug)]
pub struct ScratchGuard {
    scratch: InvocationScratch,
    cleaned: bool,
}

impl ScratchGuard {
    /// Allocate a fresh per-invocation scratch tree under `scratch_base_dir`.
    pub fn create(scratch_base_dir: &Path) -> Result<Self, SandboxError> {
        let invocation_dir = scratch_base_dir.join(format!("inv-{}", Uuid::new_v4()));
        let scratch_dir = invocation_dir.join("scratch");
        let home_dir = scratch_dir.join("home");
        let tmp_dir = scratch_dir.join("tmp");
        let cache_dir = scratch_dir.join("cache");
        let config_dir = scratch_dir.join("config");
        let data_dir = scratch_dir.join("data");
        let cargo_home_dir = scratch_dir.join("cargo");

        for dir in [
            &home_dir,
            &tmp_dir,
            &cache_dir,
            &config_dir,
            &data_dir,
            &cargo_home_dir,
        ] {
            create_private_dir(dir).map_err(|err| {
                SandboxError::ProcessFailed(format!(
                    "failed to create scratch directory {}: {err}",
                    dir.display()
                ))
            })?;
        }

        Ok(Self {
            scratch: InvocationScratch {
                invocation_dir,
                scratch_dir,
                home_dir,
                tmp_dir,
                cache_dir,
                config_dir,
                data_dir,
                cargo_home_dir,
            },
            cleaned: false,
        })
    }

    /// Borrow the underlying scratch directory layout.
    pub const fn paths(&self) -> &InvocationScratch {
        &self.scratch
    }

    /// Eagerly restore permissions and delete the scratch directory tree.
    pub fn cleanup(mut self) {
        self.cleanup_inner();
    }

    fn cleanup_inner(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        cleanup_invocation_scratch(&self.scratch.invocation_dir);
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        self.cleanup_inner();
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Seed validated relative-path files into `home_dir` with mode `0o600` on Unix.
pub fn seed_scratch_files(
    home_dir: &Path,
    entries: &[(PathBuf, String)],
) -> Result<(), SandboxError> {
    for (rel_path, content) in entries {
        let dest = home_dir.join(rel_path);
        if let Some(parent) = dest.parent() {
            create_private_dir(parent).map_err(|err| {
                SandboxError::ProcessFailed(format!(
                    "failed to create parent dir for scratch file {}: {err}",
                    rel_path.display()
                ))
            })?;
        }
        write_private_file(&dest, content.as_bytes()).map_err(|err| {
            SandboxError::ProcessFailed(format!(
                "failed to seed scratch file {}: {err}",
                rel_path.display()
            ))
        })?;
    }
    Ok(())
}

fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Recursively restore owner permissions on directories (`0o700`) and files (`0o600`),
/// ignoring symlinks so `remove_dir_all` succeeds even when confined tools write
/// read-only caches (e.g., Go module cache or Cargo registries).
pub fn make_tree_removable(root_dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(root_dir) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        set_removable_dir_perms(root_dir);
        let Ok(entries) = fs::read_dir(root_dir) else {
            return;
        };
        for entry in entries.flatten() {
            make_tree_removable(&entry.path());
        }
    } else {
        set_removable_file_perms(root_dir);
    }
}

#[cfg(unix)]
fn set_removable_dir_perms(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_removable_dir_perms(path: &Path) {
    if let Ok(mut perms) = fs::metadata(path).map(|m| m.permissions()) {
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

#[cfg(unix)]
fn set_removable_file_perms(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_removable_file_perms(path: &Path) {
    if let Ok(mut perms) = fs::metadata(path).map(|m| m.permissions()) {
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

/// Make `invocation_dir` removable and recursively delete it (best-effort).
pub fn cleanup_invocation_scratch(invocation_dir: &Path) {
    make_tree_removable(invocation_dir);
    let _ = fs::remove_dir_all(invocation_dir);
}

/// Returns true iff `key` is a VS Code / Electron terminal variable stripped from child envs.
pub fn is_vscode_env_key(key: &str) -> bool {
    key.starts_with("VSCODE_")
        || matches!(
            key,
            "ELECTRON_RUN_AS_NODE" | "TERM_PROGRAM" | "TERM_PROGRAM_VERSION" | "COLORTERM"
        )
}

/// Strip VS Code / Electron / terminal host variables from an environment map.
pub fn strip_vscode_env(env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.into_iter()
        .filter(|(k, _)| !is_vscode_env_key(k))
        .collect()
}

fn build_confined_path(extra_path: &[PathBuf]) -> String {
    let mut path_entries: Vec<PathBuf> = Vec::new();
    let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut push_abs = |p: PathBuf| {
        if p.is_absolute() && seen_paths.insert(p.clone()) {
            path_entries.push(p);
        }
    };

    for p in extra_path {
        push_abs(p.clone());
    }
    if !cfg!(windows) {
        push_abs(PathBuf::from("/opt/homebrew/bin"));
    }
    if let Some(raw_path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&raw_path) {
            push_abs(dir);
        }
    }
    if !cfg!(windows) {
        push_abs(PathBuf::from("/usr/bin"));
        push_abs(PathBuf::from("/bin"));
    }

    std::env::join_paths(&path_entries)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn insert_windows_baseline_env(env: &mut BTreeMap<String, String>, scratch: &InvocationScratch) {
    if !cfg!(windows) {
        return;
    }
    for key in [
        "SystemRoot",
        "WINDIR",
        "ComSpec",
        "COMSPEC",
        "PATHEXT",
        "SystemDrive",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "CommonProgramFiles",
        "CommonProgramFiles(x86)",
        "ProgramData",
    ] {
        if let Ok(val) = std::env::var(key) {
            env.insert(key.to_owned(), val);
        }
    }
    env.insert(
        "USERPROFILE".to_owned(),
        scratch.home_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "TEMP".to_owned(),
        scratch.tmp_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "TMP".to_owned(),
        scratch.tmp_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "APPDATA".to_owned(),
        scratch.config_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "LOCALAPPDATA".to_owned(),
        scratch.data_dir.to_string_lossy().into_owned(),
    );
}

/// Build the baseline isolated environment for a confined invocation.
///
/// Toolchain-specific environment variables (e.g., `RUSTUP_HOME`, `DEVELOPER_DIR`)
/// are only merged when supplied via `preset_env`.
pub fn build_confined_env(
    scratch: &InvocationScratch,
    extra_path: &[PathBuf],
    preset_env: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, Option<String>>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("PATH".to_owned(), build_confined_path(extra_path));
    env.insert(
        "LANG".to_owned(),
        std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".to_owned()),
    );
    env.insert(
        "GIT_CONFIG_GLOBAL".to_owned(),
        if cfg!(windows) { "NUL" } else { "/dev/null" }.to_owned(),
    );
    env.insert("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
    env.insert("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned());
    env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());

    insert_windows_baseline_env(&mut env, scratch);

    env.insert(
        "HOME".to_owned(),
        scratch.home_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "TMPDIR".to_owned(),
        scratch.tmp_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CACHE_HOME".to_owned(),
        scratch.cache_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        scratch.config_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_DATA_HOME".to_owned(),
        scratch.data_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "CARGO_HOME".to_owned(),
        scratch.cargo_home_dir.to_string_lossy().into_owned(),
    );

    for (k, v) in preset_env {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in overrides {
        match v {
            Some(val) => {
                env.insert(k.clone(), val.clone());
            }
            None => {
                env.remove(k);
            }
        }
    }
    env.remove("NODE_V8_COVERAGE");
    env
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
    fn scratch_guard_seeds_0600_files_and_cleans_readonly_trees_on_drop() {
        let base = make_temp_dir("cadre-scratch-test");
        let invocation_dir: PathBuf;
        {
            let guard = ScratchGuard::create(&base).unwrap();
            invocation_dir = guard.paths().invocation_dir.clone();
            assert!(guard.paths().home_dir.is_dir());
            assert!(guard.paths().tmp_dir.is_dir());
            assert!(guard.paths().cache_dir.is_dir());

            seed_scratch_files(
                &guard.paths().home_dir,
                &[(PathBuf::from(".config/secret.txt"), "top-secret".to_owned())],
            )
            .unwrap();
            let seeded = guard.paths().home_dir.join(".config/secret.txt");
            assert_eq!(fs::read_to_string(&seeded).unwrap(), "top-secret");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&seeded).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);

                // Create a read-only nested directory and file to ensure Drop removes it.
                let ro_dir = guard.paths().cache_dir.join("ro-mod");
                fs::create_dir_all(&ro_dir).unwrap();
                let ro_file = ro_dir.join("locked.bin");
                fs::write(&ro_file, b"immutable").unwrap();
                fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
                fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            }
        }
        assert!(
            !invocation_dir.exists(),
            "ScratchGuard::drop must clean up read-only scratch trees"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn confined_env_applies_overrides_and_strips_vscode_vars() {
        let base = make_temp_dir("cadre-env-test");
        let guard = ScratchGuard::create(&base).unwrap();
        let preset_env = BTreeMap::from([("PRESET_KEY".to_owned(), "preset".to_owned())]);
        let overrides = BTreeMap::from([
            ("CUSTOM".to_owned(), Some("value".to_owned())),
            ("GIT_TERMINAL_PROMPT".to_owned(), None),
            ("NODE_V8_COVERAGE".to_owned(), Some("/tmp/cov".to_owned())),
        ]);

        let env = build_confined_env(guard.paths(), &[], &preset_env, &overrides);
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some(guard.paths().home_dir.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("PRESET_KEY").map(String::as_str), Some("preset"));
        assert_eq!(env.get("CUSTOM").map(String::as_str), Some("value"));
        assert!(!env.contains_key("GIT_TERMINAL_PROMPT"));
        assert!(!env.contains_key("NODE_V8_COVERAGE"));
        assert!(!env.contains_key("RUSTUP_HOME"));

        let stripped = strip_vscode_env(BTreeMap::from([
            ("VSCODE_IPC_HOOK".to_owned(), "1".to_owned()),
            ("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned()),
            ("TERM_PROGRAM".to_owned(), "vscode".to_owned()),
            ("KEEP_ME".to_owned(), "yes".to_owned()),
        ]));
        assert_eq!(stripped.len(), 1);
        assert_eq!(stripped.get("KEEP_ME").map(String::as_str), Some("yes"));

        guard.cleanup();
        let _ = fs::remove_dir_all(&base);
    }
}
