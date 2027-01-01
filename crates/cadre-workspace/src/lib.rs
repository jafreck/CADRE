//! Native Copy-on-Write seed caches and isolated Git workspaces for CADRE.

pub mod cow;
pub mod error;
pub mod git;
pub mod lock;
pub mod workspace;

pub use cow::{
    CacheKeyInput, CloneOptions, CloneOutcome, CowFs, DEFAULT_CLONE_TIMEOUT, ReflinkMode,
    SeedApplyOptions, SeedCache, SeedPromoteOptions, assert_canonical_real_dir, canonical_path,
    compute_cache_seed_key, has_disallowed_seed_entries, hash_lockfiles, make_tree_removable,
    sanitize_cloned_seed_tree,
};
pub use error::{CancellationToken, WorkspaceError};
pub use git::{
    CommitAuthor, DEFAULT_GIT_TIMEOUT, GIT_MAX_BUFFER_BYTES, GitClient, GitOutput, WorktreeInfo,
    create_isolated_git_env, validate_branch_name, validate_commit_ref, validate_commit_sha,
};
pub use lock::{AsyncFileLock, AsyncFileLockGuard, FileLock, FileLockGuard, LockOptions};
pub use workspace::{
    CheckoutMode, CheckoutStrategy, DisposeOptions, GitWorkspace, GitWorkspaceConfig,
    PruneOrphansOptions, SeedSpec, WorkspaceLease,
};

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
