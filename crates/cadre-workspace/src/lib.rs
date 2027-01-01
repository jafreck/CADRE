//! Native Copy-on-Write seed caches and isolated Git workspaces for CADRE.

use cadre_sandbox::SandboxError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Errors returned by `cadre-workspace` operations.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceError {
    /// A `git` CLI invocation failed.
    #[error("git operation failed: {0}")]
    GitFailed(String),

    /// A Copy-on-Write clone or seed cache operation failed.
    #[error("copy-on-write operation failed: {0}")]
    CowFailed(String),

    /// Failed to acquire or release an OS workspace lock.
    #[error("workspace lock failed: {0}")]
    LockFailed(String),

    /// Isolated checkout `.git` integrity validation failed.
    #[error("workspace tamper detected: {0}")]
    TamperDetected(String),

    /// Invalid branch name, commit SHA, or ref.
    #[error("invalid git ref: {0}")]
    InvalidRef(String),

    /// Underlying sandbox process error.
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

impl WorkspaceError {
    /// Stable machine-readable error code shared across bindings.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::GitFailed(_) => "WORKSPACE_GIT_FAILED",
            Self::CowFailed(_) => "WORKSPACE_COW_FAILED",
            Self::LockFailed(_) => "WORKSPACE_LOCK_FAILED",
            Self::TamperDetected(_) => "WORKSPACE_TAMPER_DETECTED",
            Self::InvalidRef(_) => "WORKSPACE_INVALID_REF",
            Self::Sandbox(err) => err.code(),
        }
    }
}

/// Returns the active workspace crate version inside a `tracing` span.
#[tracing::instrument]
pub fn crate_version() -> &'static str {
    VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable_and_propagate_sandbox_codes() {
        assert_eq!(
            WorkspaceError::GitFailed("rev-parse".into()).code(),
            "WORKSPACE_GIT_FAILED"
        );
        assert_eq!(
            WorkspaceError::CowFailed("clonefile".into()).code(),
            "WORKSPACE_COW_FAILED"
        );
        assert_eq!(
            WorkspaceError::LockFailed("flock".into()).code(),
            "WORKSPACE_LOCK_FAILED"
        );
        assert_eq!(
            WorkspaceError::TamperDetected(".git/HEAD".into()).code(),
            "WORKSPACE_TAMPER_DETECTED"
        );
        assert_eq!(
            WorkspaceError::InvalidRef("..".into()).code(),
            "WORKSPACE_INVALID_REF"
        );
        let from_sandbox = WorkspaceError::from(SandboxError::Timeout("git".into()));
        assert_eq!(from_sandbox.code(), "SANDBOX_TIMEOUT");
        assert_eq!(crate_version(), VERSION);
    }
}
