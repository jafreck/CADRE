//! Opt-in, composable toolchain presets for confined builds.
//!
//! Presets are **never applied implicitly** by `Sandbox`. Callers explicitly
//! attach whichever presets they require via `SandboxOptions::presets`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::policy::{resolve_executable_realpath, strip_verbatim_prefix};
use crate::scratch::env_set;

/// Composable toolchain configuration explicitly opted into by callers.
#[must_use]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainPreset {
    /// Human-readable preset identifier.
    pub name: String,
    /// Additional read-only filesystem roots needed by this toolchain.
    pub extra_read_roots: Vec<PathBuf>,
    /// Additional directories prepended to `PATH`.
    pub extra_path: Vec<PathBuf>,
    /// Baseline environment variables supplied by this preset.
    pub env: BTreeMap<String, String>,
    /// When true, link host `~/.cargo/registry/{cache,index}/index.crates.io-*`
    /// read-only into the per-invocation scratch `CARGO_HOME` during offline runs.
    pub cargo_offline_registry: bool,
}

impl ToolchainPreset {
    /// Opt-in macOS Xcode / `CommandLineTools` SDK read roots and `DEVELOPER_DIR` / `SDKROOT`.
    pub fn macos_sdk() -> Self {
        let mut preset = Self {
            name: "macos_sdk".to_owned(),
            ..Self::default()
        };
        if !cfg!(target_os = "macos") {
            return preset;
        }

        for root in [
            "/Library/Developer",
            "/Applications/Xcode.app",
            "/Library/Preferences/com.apple.dt.Xcode.plist",
            "/private/var/db/xcode_select_link",
        ] {
            let path = PathBuf::from(root);
            if fs::symlink_metadata(&path).is_ok() {
                preset.extra_read_roots.push(path);
            }
        }

        let active = fs::canonicalize("/private/var/db/xcode_select_link")
            .unwrap_or_else(|_| PathBuf::from("/Library/Developer/CommandLineTools"));
        let is_clt = active == Path::new("/Library/Developer/CommandLineTools");
        let is_xcode = active == Path::new("/Applications/Xcode.app/Contents/Developer");
        if is_clt || is_xcode {
            let bin = if is_clt {
                active.join("usr").join("bin")
            } else {
                active
                    .join("Toolchains")
                    .join("XcodeDefault.xctoolchain")
                    .join("usr")
                    .join("bin")
            };
            let sdk = if is_clt {
                active.join("SDKs").join("MacOSX.sdk")
            } else {
                active
                    .join("Platforms")
                    .join("MacOSX.platform")
                    .join("Developer")
                    .join("SDKs")
                    .join("MacOSX.sdk")
            };
            if sdk.is_dir() {
                preset.env.insert(
                    "DEVELOPER_DIR".to_owned(),
                    active.to_string_lossy().into_owned(),
                );
                preset
                    .env
                    .insert("SDKROOT".to_owned(), sdk.to_string_lossy().into_owned());
                preset.extra_path.push(bin);
            }
        }
        preset
    }

    /// Opt-in Rust / Cargo toolchain read roots (`~/.cargo/bin`, `~/.rustup`) and
    /// offline crates.io registry cache symlinking into scratch `CARGO_HOME`.
    pub fn rust_cargo_offline() -> Self {
        Self::rust_cargo_offline_from_home(host_home_dir().as_deref())
    }

    /// Variant accepting an explicit home directory (useful for deterministic testing).
    pub fn rust_cargo_offline_from_home(host_home: Option<&Path>) -> Self {
        let mut preset = Self {
            name: "rust_cargo_offline".to_owned(),
            cargo_offline_registry: true,
            ..Self::default()
        };
        let Some(home) = host_home else {
            return preset;
        };

        let cargo_bin = home.join(".cargo").join("bin");
        let rustup_home = home.join(".rustup");
        let rustup_toolchains = rustup_home.join("toolchains");
        let rustup_settings = rustup_home.join("settings.toml");

        for candidate in [&cargo_bin, &rustup_toolchains, &rustup_settings] {
            if let Ok(real) = fs::canonicalize(candidate).map(strip_verbatim_prefix) {
                let candidate_canonical_parent = candidate
                    .parent()
                    .and_then(|p| fs::canonicalize(p).map(strip_verbatim_prefix).ok())
                    .and_then(|p| candidate.file_name().map(|n| p.join(n)));
                if candidate_canonical_parent.as_deref() == Some(real.as_path()) {
                    preset.extra_read_roots.push(real);
                }
            }
        }

        if cargo_bin.is_dir() {
            preset.extra_path.push(cargo_bin);
        }
        preset.env.insert(
            "RUSTUP_HOME".to_owned(),
            rustup_home.to_string_lossy().into_owned(),
        );
        preset
            .env
            .insert("RUSTUP_AUTO_INSTALL".to_owned(), "0".to_owned());
        preset
    }

    /// Opt-in Node.js runtime & prefix read roots discovered from `PATH`.
    pub fn node() -> Self {
        let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|raw| std::env::split_paths(&raw).collect())
            .unwrap_or_default();
        Self::node_from_path_dirs(&path_dirs)
    }

    /// Variant discovering `node` from explicit `PATH` directories (for testing).
    pub fn node_from_path_dirs(path_dirs: &[PathBuf]) -> Self {
        let mut preset = Self {
            name: "node".to_owned(),
            ..Self::default()
        };
        let Some(node_real) = resolve_executable_realpath("node", path_dirs) else {
            return preset;
        };
        preset.extra_read_roots.push(node_real.clone());
        if let Some(bin_dir) = node_real.parent() {
            preset.extra_path.push(bin_dir.to_path_buf());
            preset.extra_read_roots.push(bin_dir.to_path_buf());
            if let Some(prefix) = bin_dir.parent()
                && prefix.parent().is_some()
            {
                preset.extra_read_roots.push(prefix.to_path_buf());
            }
        }
        preset
    }

    /// Merge multiple presets into a single deduplicated preset (later presets override env keys).
    pub fn combine(presets: &[Self]) -> Self {
        let mut combined = Self {
            name: presets
                .iter()
                .map(|p| p.name.as_str())
                .filter(|n| !n.is_empty())
                .collect::<Vec<_>>()
                .join("+"),
            ..Self::default()
        };
        let mut seen_reads = BTreeSet::new();
        let mut seen_path = BTreeSet::new();
        for preset in presets {
            for r in &preset.extra_read_roots {
                if seen_reads.insert(r.clone()) {
                    combined.extra_read_roots.push(r.clone());
                }
            }
            for p in &preset.extra_path {
                if seen_path.insert(p.clone()) {
                    combined.extra_path.push(p.clone());
                }
            }
            for (k, v) in &preset.env {
                env_set(&mut combined.env, k.clone(), v.clone());
            }
            combined.cargo_offline_registry |= preset.cargo_offline_registry;
        }
        combined
    }
}

/// Resolve the current user's host home directory from environment variables.
pub fn host_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// Symlink host `~/.cargo/registry/{cache,index}/index.crates.io-<16hex>` into
/// `cargo_home_dir` and append their real paths to `extra_reads`.
pub fn wire_cargo_offline_registry(
    host_home: &Path,
    cargo_home_dir: &Path,
    extra_reads: &mut Vec<PathBuf>,
) {
    for kind in ["cache", "index"] {
        let source = host_home.join(".cargo").join("registry").join(kind);
        let Ok(entries) = fs::read_dir(&source) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !is_crates_io_index_dir(name) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let cache_path = entry.path();
            let Ok(real) = fs::canonicalize(&cache_path).map(strip_verbatim_prefix) else {
                continue;
            };
            let dest_parent = cargo_home_dir.join("registry").join(kind);
            if fs::create_dir_all(&dest_parent).is_err() {
                continue;
            }
            let link_path = dest_parent.join(name);
            if symlink_dir(&real, &link_path).is_ok() {
                extra_reads.push(real);
            }
        }
    }
}

fn is_crates_io_index_dir(name: &str) -> bool {
    let Some(hex_part) = name.strip_prefix("index.crates.io-") else {
        return false;
    };
    hex_part.len() == 16
        && hex_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(unix)]
fn symlink_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn symlink_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(src, dst)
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
    fn crates_io_index_dir_pattern_matches_exact_hex() {
        assert!(is_crates_io_index_dir("index.crates.io-6f17d22bba15001f"));
        assert!(!is_crates_io_index_dir("index.crates.io-6f17d22bba15001"));
        assert!(!is_crates_io_index_dir("index.crates.io-6f17d22bba15001G"));
        assert!(!is_crates_io_index_dir("other-6f17d22bba15001f"));
    }

    #[test]
    fn rust_cargo_offline_wires_expected_roots_and_symlinks() {
        let root = make_temp_dir("cadre-preset-rust");
        let fake_home = root.join("home");
        let cargo_bin = fake_home.join(".cargo").join("bin");
        let cache_dir = fake_home
            .join(".cargo")
            .join("registry")
            .join("cache")
            .join("index.crates.io-0123456789abcdef");
        let rustup_tc = fake_home.join(".rustup").join("toolchains");
        fs::create_dir_all(&cargo_bin).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&rustup_tc).unwrap();
        fs::write(
            fake_home.join(".rustup").join("settings.toml"),
            "version = \"12\"\n",
        )
        .unwrap();

        let preset = ToolchainPreset::rust_cargo_offline_from_home(Some(&fake_home));
        assert!(preset.cargo_offline_registry);
        assert_eq!(
            preset.env.get("RUSTUP_AUTO_INSTALL").map(String::as_str),
            Some("0")
        );
        assert!(preset.extra_read_roots.contains(&strip_verbatim_prefix(
            fs::canonicalize(&cargo_bin).unwrap()
        )));
        assert!(preset.extra_read_roots.contains(&strip_verbatim_prefix(
            fs::canonicalize(&rustup_tc).unwrap()
        )));

        let can_symlink = {
            let probe_link = root.join("symlink-probe");
            match symlink_dir(&cache_dir, &probe_link) {
                Ok(()) => {
                    let _ = fs::remove_dir(&probe_link).or_else(|_| fs::remove_file(&probe_link));
                    true
                }
                Err(err)
                    if cfg!(windows)
                        && (err.kind() == std::io::ErrorKind::PermissionDenied
                            || err.raw_os_error() == Some(1314)) =>
                {
                    eprintln!(
                        "note: skipping symlink assertions in \
                         rust_cargo_offline_wires_expected_roots_and_symlinks \
                         (Windows symlink privilege not held: {err})"
                    );
                    false
                }
                Err(err) => panic!("unexpected symlink_dir failure: {err}"),
            }
        };

        let scratch_cargo = root.join("scratch-cargo");
        fs::create_dir_all(&scratch_cargo).unwrap();
        let mut extra_reads = Vec::new();
        wire_cargo_offline_registry(&fake_home, &scratch_cargo, &mut extra_reads);
        if can_symlink {
            assert_eq!(extra_reads.len(), 1);
            assert!(
                scratch_cargo
                    .join("registry")
                    .join("cache")
                    .join("index.crates.io-0123456789abcdef")
                    .exists()
            );
        } else {
            assert_eq!(extra_reads, Vec::<PathBuf>::new());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn combine_merges_and_deduplicates_presets() {
        let a = ToolchainPreset {
            name: "a".to_owned(),
            extra_read_roots: vec![PathBuf::from("/opt/a"), PathBuf::from("/opt/shared")],
            extra_path: vec![PathBuf::from("/opt/a/bin")],
            env: BTreeMap::from([("K".to_owned(), "1".to_owned())]),
            cargo_offline_registry: false,
        };
        let b = ToolchainPreset {
            name: "b".to_owned(),
            extra_read_roots: vec![PathBuf::from("/opt/shared"), PathBuf::from("/opt/b")],
            extra_path: vec![PathBuf::from("/opt/a/bin"), PathBuf::from("/opt/b/bin")],
            env: BTreeMap::from([("K".to_owned(), "2".to_owned())]),
            cargo_offline_registry: true,
        };
        let merged = ToolchainPreset::combine(&[a, b]);
        assert_eq!(merged.name, "a+b");
        assert_eq!(merged.extra_read_roots.len(), 3);
        assert_eq!(merged.extra_path.len(), 2);
        assert_eq!(merged.env.get("K").map(String::as_str), Some("2"));
        assert!(merged.cargo_offline_registry);
    }
}
