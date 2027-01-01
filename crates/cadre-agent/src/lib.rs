//! Layer 2 ACP-first agent runtime, launch profiles, and Claude `stream-json` fallback.

use cadre_sandbox::SandboxError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Errors returned by `cadre-agent` operations.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentError {
    /// An ACP or `stream-json` protocol framing/schema error occurred.
    #[error("agent protocol error: {0}")]
    ProtocolError(String),

    /// Failed to launch or initialize the agent subprocess.
    #[error("agent launch failed: {0}")]
    LaunchFailed(String),

    /// The configured `ToolPolicy` rejected an agent permission request.
    #[error("agent tool permission denied: {0}")]
    PermissionDenied(String),

    /// Upstream provider rate limit prevented execution.
    #[error("agent rate limited: {0}")]
    RateLimited(String),

    /// The agent invocation was cancelled.
    #[error("agent invocation cancelled: {0}")]
    Cancelled(String),

    /// Underlying sandbox error.
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

impl AgentError {
    /// Stable machine-readable error code shared across bindings.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ProtocolError(_) => "AGENT_PROTOCOL_ERROR",
            Self::LaunchFailed(_) => "AGENT_LAUNCH_FAILED",
            Self::PermissionDenied(_) => "AGENT_PERMISSION_DENIED",
            Self::RateLimited(_) => "AGENT_RATE_LIMITED",
            Self::Cancelled(_) => "AGENT_CANCELLED",
            Self::Sandbox(err) => err.code(),
        }
    }
}

/// Returns the active agent crate version inside a `tracing` span.
#[tracing::instrument]
pub fn crate_version() -> &'static str {
    VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            AgentError::ProtocolError("eof".into()).code(),
            "AGENT_PROTOCOL_ERROR"
        );
        assert_eq!(
            AgentError::LaunchFailed("not found".into()).code(),
            "AGENT_LAUNCH_FAILED"
        );
        assert_eq!(
            AgentError::PermissionDenied("shell".into()).code(),
            "AGENT_PERMISSION_DENIED"
        );
        assert_eq!(
            AgentError::RateLimited("429".into()).code(),
            "AGENT_RATE_LIMITED"
        );
        assert_eq!(
            AgentError::Cancelled("user".into()).code(),
            "AGENT_CANCELLED"
        );
        assert_eq!(
            AgentError::from(SandboxError::DriverUnavailable("none".into())).code(),
            "SANDBOX_DRIVER_UNAVAILABLE"
        );
        assert_eq!(crate_version(), VERSION);
    }
}
