//! Isolated git worktree management, cross-process locks, and copy-on-write seed caching for CADRE.

pub mod error;
pub mod lock;
pub mod types;

pub use error::{Result, WorkspaceError, WorkspaceErrorCode};
pub use lock::{AsyncFileLock, DEFAULT_LOCK_TIMEOUT};
pub use types::{
    CheckoutMode, CheckoutModeKind, CheckoutRequest, CommitOptions, CommitResult, PruneOptions,
    PruneResult, ReleaseOptions, SeedConfig, WorkspaceConfig, WorkspaceLeaseInfo,
};
