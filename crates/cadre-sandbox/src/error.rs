//! Typed error hierarchy with stable machine-readable `.code()` identifiers.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned by `cadre-sandbox` operations.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxError {
    /// A filesystem or network policy rule was violated or rejected.
    #[error("sandbox policy denied: {0}")]
    PolicyDenied(String),

    /// No compatible confinement driver is available on the host.
    #[error("sandbox driver unavailable: {0}")]
    DriverUnavailable(String),

    /// Execution exceeded its inactivity, progress, or total timeout budget.
    #[error("sandbox execution timed out: {0}")]
    Timeout(String),

    /// Execution was cancelled by the caller.
    #[error("sandbox execution cancelled: {0}")]
    Cancelled(String),

    /// The confined process failed to spawn or terminated unexpectedly.
    #[error("sandbox process failed: {0}")]
    ProcessFailed(String),

    /// The required `cadre-helper` binary could not be located.
    #[error("cadre-helper missing: {0}")]
    HelperMissing(String),
}

impl SandboxError {
    /// Stable machine-readable error code shared across Rust, Node, and Python bindings.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::PolicyDenied(_) => "SANDBOX_POLICY_DENIED",
            Self::DriverUnavailable(_) => "SANDBOX_DRIVER_UNAVAILABLE",
            Self::Timeout(_) => "SANDBOX_TIMEOUT",
            Self::Cancelled(_) => "SANDBOX_CANCELLED",
            Self::ProcessFailed(_) => "SANDBOX_PROCESS_FAILED",
            Self::HelperMissing(_) => "SANDBOX_HELPER_MISSING",
        }
    }
}
