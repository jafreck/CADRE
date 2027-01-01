use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tracing::warn;
use uuid::Uuid;

use crate::error::{Result, SandboxError};
use crate::path::{
    canonicalize_existing, ensure_no_symlink_components, reject_symlink_escape, remove_tree_force,
    validate_non_empty_no_nul, validate_relative_subpath,
};
use crate::types::ScratchFile;

/// Per-invocation isolated scratch directory providing generic `HOME`, `TMPDIR`,
/// and XDG base directories (`cache`, `config`, `data`) with RAII cleanup.
#[derive(Debug)]
pub struct InvocationScratch {
    root: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    cache: PathBuf,
    config: PathBuf,
    data: PathBuf,
    cleaned: bool,
}

impl InvocationScratch {
    /// Creates a new isolated scratch directory under `base_dir` with `0o700` subdirs
    /// and seeds any requested `files` with strict path and symlink-escape validation.
    pub fn create(base_dir: &Path, files: &[ScratchFile]) -> Result<Self> {
        validate_non_empty_no_nul(base_dir, "scratch_base_dir")?;

        fs::create_dir_all(base_dir).map_err(|e| {
            SandboxError::io(
                format!("failed to create scratch base dir {}", base_dir.display()),
                &e,
            )
        })?;

        let raw_root = base_dir.join(format!("inv-{}", Uuid::new_v4().simple()));
        create_private_dir(&raw_root)?;

        // Canonicalize root so drivers (e.g. macOS Seatbelt /private/var) see real kernel paths.
        let root = canonicalize_existing(&raw_root)?;

        let home = root.join("home");
        let tmp = root.join("tmp");
        let cache = root.join("cache");
        let config = root.join("config");
        let data = root.join("data");

        let mut scratch = Self {
            root,
            home,
            tmp,
            cache,
            config,
            data,
            cleaned: false,
        };

        for dir in [
            &scratch.home,
            &scratch.tmp,
            &scratch.cache,
            &scratch.config,
            &scratch.data,
        ] {
            create_private_dir(dir)?;
        }

        for file in files {
            scratch.seed_file(file)?;
        }

        Ok(scratch)
    }

    fn seed_file(&mut self, file: &ScratchFile) -> Result<()> {
        let rel = validate_relative_subpath(&file.relative_path)?;
        ensure_no_symlink_components(&self.root, &rel)?;

        let dest = self.root.join(&rel);
        if let Some(parent) = dest.parent() {
            create_private_dir_all_under(&self.root, parent)?;
        }

        // Re-verify no symlink was introduced before opening the file.
        ensure_no_symlink_components(&self.root, &rel)?;

        write_private_file(&dest, file.content.as_bytes(), file.executable)?;

        // Final containment verification after creation.
        reject_symlink_escape(&self.root, &dest)?;
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn tmp(&self) -> &Path {
        &self.tmp
    }

    pub fn cache(&self) -> &Path {
        &self.cache
    }

    pub fn config(&self) -> &Path {
        &self.config
    }

    pub fn data(&self) -> &Path {
        &self.data
    }

    /// Returns the generic scratch environment variables (`HOME`, `TMPDIR`, `XDG_*`).
    pub fn env_vars(&self) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        vars.insert("HOME".to_string(), self.home.to_string_lossy().into_owned());
        vars.insert(
            "TMPDIR".to_string(),
            self.tmp.to_string_lossy().into_owned(),
        );
        vars.insert(
            "XDG_CACHE_HOME".to_string(),
            self.cache.to_string_lossy().into_owned(),
        );
        vars.insert(
            "XDG_CONFIG_HOME".to_string(),
            self.config.to_string_lossy().into_owned(),
        );
        vars.insert(
            "XDG_DATA_HOME".to_string(),
            self.data.to_string_lossy().into_owned(),
        );

        #[cfg(windows)]
        {
            let tmp_str = self.tmp.to_string_lossy().into_owned();
            vars.insert("TEMP".to_string(), tmp_str.clone());
            vars.insert("TMP".to_string(), tmp_str);
        }

        vars
    }

    /// Explicitly removes the scratch tree immediately and returns any I/O error.
    pub fn cleanup_now(mut self) -> io::Result<()> {
        self.cleaned = true;
        remove_tree_force(&self.root)
    }
}

impl Drop for InvocationScratch {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        if let Err(err) = remove_tree_force(&self.root) {
            warn!(
                path = %self.root.display(),
                error = %err,
                "failed to remove invocation scratch directory on drop"
            );
        }
    }
}

fn create_private_dir(path: &Path) -> Result<()> {
    fs::create_dir(path).map_err(|e| {
        SandboxError::io(
            format!("failed to create scratch directory {}", path.display()),
            &e,
        )
    })?;
    set_dir_mode_0700(path)?;
    Ok(())
}

fn create_private_dir_all_under(root: &Path, target: &Path) -> Result<()> {
    let rel = target.strip_prefix(root).map_err(|_| {
        SandboxError::policy_violation(format!(
            "scratch directory {} escapes root {}",
            target.display(),
            root.display()
        ))
    })?;

    let mut cursor = root.to_path_buf();
    for comp in rel.components() {
        cursor.push(comp.as_os_str());
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SandboxError::policy_violation(format!(
                        "symlink parent rejected in scratch dir: {}",
                        cursor.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(SandboxError::invalid_path(format!(
                        "scratch parent exists and is not a directory: {}",
                        cursor.display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                create_private_dir(&cursor)?;
            }
            Err(e) => {
                return Err(SandboxError::io(
                    format!("failed to stat scratch dir {}", cursor.display()),
                    &e,
                ));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_dir_mode_0700(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| {
        SandboxError::io(
            format!("failed to set 0700 permissions on {}", path.display()),
            &e,
        )
    })
}

#[cfg(not(unix))]
fn set_dir_mode_0700(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mode = if executable { 0o700 } else { 0o600 };
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| {
            SandboxError::io(
                format!("failed to create scratch file {}", path.display()),
                &e,
            )
        })?;

    file.write_all(bytes).map_err(|e| {
        SandboxError::io(
            format!("failed to write scratch file {}", path.display()),
            &e,
        )
    })?;

    // Explicitly enforce mode on the open O_NOFOLLOW descriptor (fchmod) regardless of umask.
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|e| {
            SandboxError::io(
                format!(
                    "failed to set permissions on scratch file {}",
                    path.display()
                ),
                &e,
            )
        })?;

    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8], _executable: bool) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| {
            SandboxError::io(
                format!("failed to create scratch file {}", path.display()),
                &e,
            )
        })?;

    file.write_all(bytes).map_err(|e| {
        SandboxError::io(
            format!("failed to write scratch file {}", path.display()),
            &e,
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("cadre-scratch-test-{name}-{}", Uuid::new_v4()))
    }

    #[test]
    fn scratch_creates_generic_layout_and_cleans_up_on_drop() {
        let base = base_temp("layout");
        let root_path;
        {
            let scratch = InvocationScratch::create(
                &base,
                &[ScratchFile {
                    relative_path: PathBuf::from("config/app/settings.toml"),
                    content: "enabled = true\n".to_string(),
                    executable: false,
                }],
            )
            .unwrap();

            root_path = scratch.root().to_path_buf();
            assert!(scratch.home().is_dir());
            assert!(scratch.tmp().is_dir());
            assert!(scratch.cache().is_dir());
            assert!(scratch.config().is_dir());
            assert!(scratch.data().is_dir());

            let seeded = scratch.root().join("config/app/settings.toml");
            assert_eq!(fs::read_to_string(&seeded).unwrap(), "enabled = true\n");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = fs::metadata(scratch.home()).unwrap().permissions().mode() & 0o777;
                assert_eq!(dir_mode, 0o700);
                let file_mode = fs::metadata(&seeded).unwrap().permissions().mode() & 0o777;
                assert_eq!(file_mode, 0o600);
            }

            let env = scratch.env_vars();
            assert_eq!(env.get("HOME").unwrap(), &scratch.home().to_string_lossy());
            assert_eq!(env.get("TMPDIR").unwrap(), &scratch.tmp().to_string_lossy());
            assert_eq!(
                env.get("XDG_CACHE_HOME").unwrap(),
                &scratch.cache().to_string_lossy()
            );
            assert_eq!(
                env.get("XDG_CONFIG_HOME").unwrap(),
                &scratch.config().to_string_lossy()
            );
            assert_eq!(
                env.get("XDG_DATA_HOME").unwrap(),
                &scratch.data().to_string_lossy()
            );
        }

        assert!(!root_path.exists());
        let _ = remove_tree_force(&base);
    }

    #[test]
    fn scratch_rejects_traversal_and_absolute_paths() {
        let base = base_temp("reject");

        let err = InvocationScratch::create(
            &base,
            &[ScratchFile {
                relative_path: PathBuf::from("../escape.txt"),
                content: "nope".to_string(),
                executable: false,
            }],
        )
        .unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::PolicyViolation);

        let err = InvocationScratch::create(
            &base,
            &[ScratchFile {
                relative_path: PathBuf::from("/tmp/abs.txt"),
                content: "nope".to_string(),
                executable: false,
            }],
        )
        .unwrap_err();
        assert_eq!(err.code, crate::error::SandboxErrorCode::PolicyViolation);

        let _ = remove_tree_force(&base);
    }

    #[cfg(unix)]
    #[test]
    fn scratch_drop_removes_readonly_files_created_inside() {
        use std::os::unix::fs::PermissionsExt;

        let base = base_temp("readonly");
        let root_path;
        {
            let scratch = InvocationScratch::create(&base, &[]).unwrap();
            root_path = scratch.root().to_path_buf();
            let sub = scratch.tmp().join("locked");
            fs::create_dir(&sub).unwrap();
            let file = sub.join("f.txt");
            fs::write(&file, "hello").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();
        }
        assert!(!root_path.exists());
        let _ = remove_tree_force(&base);
    }
}
