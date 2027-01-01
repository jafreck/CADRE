use std::fmt;

use cadre_sandbox::{SandboxError, SandboxErrorCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Structured error code for `cadre-workspace` failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WorkspaceErrorCode {
    /// Invalid configuration or request parameters.
    InvalidConfig,
    /// Invalid, non-normalized, or inaccessible path.
    InvalidPath,
    /// Invalid or unsafe git ref, branch name, or identifier.
    InvalidRef,
    /// Path escape, symlink traversal, or security policy violation.
    PolicyViolation,
    /// Underlying `git` CLI invocation failed.
    GitFailed,
    /// Timed out waiting to acquire a cross-process file lock.
    LockTimeout,
    /// Operation was cancelled via cancellation token.
    Cancelled,
    /// Detected `.git` pointer, directory, or metadata tampering.
    TamperDetected,
    /// Copy-on-write seed cache hashing, promotion, or hydration error.
    SeedError,
    /// Requested resource (worktree, branch, ref) was not found.
    NotFound,
    /// Target worktree path or branch already exists.
    AlreadyExists,
    /// Underlying OS I/O error.
    Io,
}

/// Structured error returned by `cadre-workspace` operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceError {
    pub code: WorkspaceErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl WorkspaceError {
    pub fn new(code: WorkspaceErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid_config(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::InvalidConfig, message)
    }

    pub fn invalid_path(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::InvalidPath, message)
    }

    pub fn invalid_ref(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::InvalidRef, message)
    }

    pub fn policy_violation(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::PolicyViolation, message)
    }

    pub fn git_failed(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::GitFailed, message)
    }

    pub fn lock_timeout(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::LockTimeout, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::Cancelled, message)
    }

    pub fn tamper_detected(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::TamperDetected, message)
    }

    pub fn seed_error(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::SeedError, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::NotFound, message)
    }

    pub fn already_exists(message: impl Into<String>) -> Self {
        Self::new(WorkspaceErrorCode::AlreadyExists, message)
    }

    pub fn io(context: impl Into<String>, err: &std::io::Error) -> Self {
        Self::new(WorkspaceErrorCode::Io, format!("{}: {err}", context.into())).with_details(
            serde_json::json!({
                "ioKind": format!("{:?}", err.kind()),
                "rawOsError": err.raw_os_error(),
            }),
        )
    }
}

impl From<SandboxError> for WorkspaceError {
    fn from(err: SandboxError) -> Self {
        let code = match err.code {
            SandboxErrorCode::InvalidConfig => WorkspaceErrorCode::InvalidConfig,
            SandboxErrorCode::InvalidPath => WorkspaceErrorCode::InvalidPath,
            SandboxErrorCode::PolicyViolation => WorkspaceErrorCode::PolicyViolation,
            SandboxErrorCode::Cancelled => WorkspaceErrorCode::Cancelled,
            SandboxErrorCode::Io
            | SandboxErrorCode::DriverUnavailable
            | SandboxErrorCode::SpawnFailed
            | SandboxErrorCode::Timeout
            | SandboxErrorCode::VerifyFailed
            | SandboxErrorCode::DriverError => WorkspaceErrorCode::Io,
        };
        Self {
            code,
            message: err.message,
            details: err.details,
        }
    }
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}] {}", self.code, self.message)
    }
}

impl std::error::Error for WorkspaceError {}

/// Result alias for `cadre-workspace`.
pub type Result<T> = std::result::Result<T, WorkspaceError>;
