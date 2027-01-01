//! Native Copy-on-Write seed caches and isolated Git workspaces for CADRE.

pub mod cow;
pub mod error;
pub mod lock;

pub use cow::{
    CloneOptions, CloneOutcome, CowFs, DEFAULT_CLONE_TIMEOUT, ReflinkMode,
    assert_canonical_real_dir, canonical_path, make_tree_removable,
};
pub use error::{CancellationToken, WorkspaceError};
pub use lock::{AsyncFileLock, AsyncFileLockGuard, FileLock, FileLockGuard, LockOptions};

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns the active workspace crate version inside a `tracing` span.
#[tracing::instrument]
pub fn crate_version() -> &'static str {
    VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_matches_cargo_pkg_version() {
        assert_eq!(crate_version(), VERSION);
    }
}
