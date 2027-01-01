//! Typed error contract and cooperative cancellation token for `cadre-workspace`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cadre_sandbox::SandboxError;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Notify;

/// Errors returned by `cadre-workspace` operations.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceError {
    /// A `git` CLI invocation failed.
    #[error("git operation failed ({command}): {stderr}")]
    GitFailed {
        /// Human-readable command summary.
        command: String,
        /// Process exit code, if the process exited normally.
        exit_code: Option<i32>,
        /// Trimmed stderr (or fallback failure detail).
        stderr: String,
    },

    /// The target path is not a valid Git repository or bare `.git` directory.
    #[error("not a git repository: {0}")]
    NotARepo(String),

    /// Invalid branch name, commit SHA, lease identifier, or ref.
    #[error("invalid git ref: {0}")]
    InvalidRef(String),

    /// Workspace `.git` pointer or isolated repository integrity validation failed.
    #[error("workspace tamper detected: {0}")]
    TamperDetected(String),

    /// A Copy-on-Write clone or filesystem replication operation failed.
    #[error("copy-on-write operation failed: {0}")]
    CowFailed(String),

    /// A seed cache path, segment, or tree failed security sanitization or validation.
    #[error("unsafe seed cache entry: {0}")]
    SeedUnsafe(String),

    /// Failed to acquire or release an OS workspace lock.
    #[error("workspace lock failed: {0}")]
    LockFailed(String),

    /// General filesystem I/O failure.
    #[error("workspace I/O error: {0}")]
    IoError(String),

    /// A workspace operation exceeded its timeout budget.
    #[error("workspace operation timed out: {0}")]
    Timeout(String),

    /// A workspace operation was cooperatively cancelled.
    #[error("workspace operation cancelled: {0}")]
    Cancelled(String),

    /// Underlying sandbox process error.
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

impl WorkspaceError {
    /// Construct a [`WorkspaceError::GitFailed`] error with normalized detail.
    pub fn git_failed(
        command: impl Into<String>,
        exit_code: Option<i32>,
        stderr: impl Into<String>,
    ) -> Self {
        let trimmed = stderr.into().trim().to_owned();
        let detail = if trimmed.is_empty() {
            "unknown git failure".to_owned()
        } else {
            trimmed
        };
        Self::GitFailed {
            command: command.into(),
            exit_code,
            stderr: detail,
        }
    }

    /// Wrap a `std::io::Error` with contextual information.
    pub fn io(context: impl std::fmt::Display, err: &std::io::Error) -> Self {
        Self::IoError(format!("{context}: {err}"))
    }

    /// Stable machine-readable error code shared across Rust, Node, and Python bindings.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::GitFailed { .. } => "WORKSPACE_GIT_FAILED",
            Self::NotARepo(_) => "WORKSPACE_NOT_A_REPO",
            Self::InvalidRef(_) => "WORKSPACE_INVALID_REF",
            Self::TamperDetected(_) => "WORKSPACE_TAMPER_DETECTED",
            Self::CowFailed(_) => "WORKSPACE_COW_FAILED",
            Self::SeedUnsafe(_) => "WORKSPACE_SEED_UNSAFE",
            Self::LockFailed(_) => "WORKSPACE_LOCK_FAILED",
            Self::IoError(_) => "WORKSPACE_IO_ERROR",
            Self::Timeout(_) => "WORKSPACE_TIMEOUT",
            Self::Cancelled(_) => "WORKSPACE_CANCELLED",
            Self::Sandbox(err) => err.code(),
        }
    }
}

/// Lightweight, thread-safe cooperative cancellation token usable across both
/// async Tokio tasks and synchronous `spawn_blocking` filesystem operations.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

#[derive(Debug, Default)]
struct CancellationInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancellationToken {
    /// Create a fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Signal cancellation to all clones and wake any async waiters.
    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            self.inner.notify.notify_waiters();
        }
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Returns `Err(WorkspaceError::Cancelled(_))` if cancellation has been requested.
    pub fn check(&self, context: &str) -> Result<(), WorkspaceError> {
        if self.is_cancelled() {
            Err(WorkspaceError::Cancelled(context.to_owned()))
        } else {
            Ok(())
        }
    }

    /// Asynchronously wait until [`Self::cancel`] is called.
    pub async fn cancelled(&self) {
        loop {
            let mut notified = std::pin::pin!(self.inner.notify.notified());
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable_and_propagate_sandbox_codes() {
        let cases = [
            (
                WorkspaceError::git_failed("git rev-parse", Some(128), "bad revision"),
                "WORKSPACE_GIT_FAILED",
            ),
            (
                WorkspaceError::NotARepo("/tmp/nope".into()),
                "WORKSPACE_NOT_A_REPO",
            ),
            (
                WorkspaceError::InvalidRef("--bad".into()),
                "WORKSPACE_INVALID_REF",
            ),
            (
                WorkspaceError::TamperDetected(".git modified".into()),
                "WORKSPACE_TAMPER_DETECTED",
            ),
            (
                WorkspaceError::CowFailed("clonefile ENOTSUP".into()),
                "WORKSPACE_COW_FAILED",
            ),
            (
                WorkspaceError::SeedUnsafe("symlink".into()),
                "WORKSPACE_SEED_UNSAFE",
            ),
            (
                WorkspaceError::LockFailed("flock".into()),
                "WORKSPACE_LOCK_FAILED",
            ),
            (WorkspaceError::IoError("read".into()), "WORKSPACE_IO_ERROR"),
            (WorkspaceError::Timeout("clone".into()), "WORKSPACE_TIMEOUT"),
            (
                WorkspaceError::Cancelled("aborted".into()),
                "WORKSPACE_CANCELLED",
            ),
            (
                WorkspaceError::from(SandboxError::Timeout("git".into())),
                "SANDBOX_TIMEOUT",
            ),
        ];

        for (err, expected) in cases {
            assert_eq!(err.code(), expected);
        }
    }

    #[tokio::test]
    async fn cancellation_token_wakes_waiters_and_reports_state() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        assert!(token.check("op").is_ok());

        let waiter_token = token.clone();
        let waiter = tokio::spawn(async move {
            waiter_token.cancelled().await;
        });

        tokio::task::yield_now().await;
        token.cancel();
        waiter.await.unwrap();

        assert!(token.is_cancelled());
        let err = token.check("clone").unwrap_err();
        assert_eq!(err.code(), "WORKSPACE_CANCELLED");
    }
}
