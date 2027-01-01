//! Isolated git worktree management, cross-process locks, and copy-on-write seed caching for CADRE.

pub mod cow;
pub mod error;
pub mod git;
pub mod lock;
pub mod types;
pub mod workspace;

pub use cow::{
    CloneMethod, HydrateResult, SanitizeReport, SeedCache, clone_dir_cow, compute_seed_key,
    sanitize_tree,
};
pub use error::{Result, WorkspaceError, WorkspaceErrorCode};
pub use lock::{AsyncFileLock, DEFAULT_LOCK_TIMEOUT};
pub use types::{
    CheckoutMode, CheckoutModeKind, CheckoutRequest, CommitOptions, CommitResult, PruneOptions,
    PruneResult, ReleaseOptions, SeedConfig, WorkspaceConfig, WorkspaceLeaseInfo,
};
pub use workspace::{GitWorkspace, WorkspaceLease};
