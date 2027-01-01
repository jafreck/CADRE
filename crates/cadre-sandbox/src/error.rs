use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Structured error code for `cadre-sandbox` failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SandboxErrorCode {
    /// Invalid configuration or request parameters.
    InvalidConfig,
    /// Invalid, non-normalized, or inaccessible path.
    InvalidPath,
    /// Filesystem, symlink, or security policy violation.
    PolicyViolation,
    /// Requested or auto-selected confinement driver is unavailable.
    DriverUnavailable,
    /// Failed to spawn the confined process.
    SpawnFailed,
    /// Underlying OS I/O error.
    Io,
    /// Execution exceeded one of the configured timeout axes.
    Timeout,
    /// Execution was cancelled via cancellation token.
    Cancelled,
    /// `Sandbox::verify` detected a broken or inactive confinement setup.
    VerifyFailed,
    /// Driver-specific runtime or teardown failure.
    DriverError,
}

/// Structured error returned by `cadre-sandbox` operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SandboxError {
    pub code: SandboxErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl SandboxError {
    pub fn new(code: SandboxErrorCode, message: impl Into<String>) -> Self {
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
        Self::new(SandboxErrorCode::InvalidConfig, message)
    }

    pub fn invalid_path(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::InvalidPath, message)
    }

    pub fn policy_violation(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::PolicyViolation, message)
    }

    pub fn driver_unavailable(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::DriverUnavailable, message)
    }

    pub fn spawn_failed(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::SpawnFailed, message)
    }

    pub fn io(context: impl Into<String>, err: &std::io::Error) -> Self {
        Self::new(SandboxErrorCode::Io, format!("{}: {err}", context.into())).with_details(
            serde_json::json!({
                "ioKind": format!("{:?}", err.kind()),
                "rawOsError": err.raw_os_error(),
            }),
        )
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::Timeout, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::Cancelled, message)
    }

    pub fn verify_failed(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::VerifyFailed, message)
    }

    pub fn driver_error(message: impl Into<String>) -> Self {
        Self::new(SandboxErrorCode::DriverError, message)
    }
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}] {}", self.code, self.message)
    }
}

impl std::error::Error for SandboxError {}

/// Result alias for `cadre-sandbox`.
pub type Result<T> = std::result::Result<T, SandboxError>;
