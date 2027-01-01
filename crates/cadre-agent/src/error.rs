//! Typed errors with stable machine-readable `.code()` strings for `cadre-agent`.

use cadre_sandbox::SandboxError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned by `cadre-agent` operations.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentError {
    /// Upstream provider rate limit prevented execution.
    #[error("agent rate limited: {message}")]
    RateLimited {
        /// Diagnostic message describing the rate limit.
        message: String,
        /// Optional retry-after hint in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },

    /// Transient network or upstream transport failure.
    #[error("agent transport error: {message}")]
    TransportError {
        /// Diagnostic message describing the transport error.
        message: String,
        /// Optional retry-after hint in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },

    /// Authentication or authorization failure against the provider.
    #[error("agent authentication error: {0}")]
    AuthError(String),

    /// Agent CLI invocation or configuration flag failure.
    #[error("agent CLI error: {0}")]
    CliError(String),

    /// The agent invocation exceeded a configured timeout axis.
    #[error("agent invocation timed out: {0}")]
    Timeout(String),

    /// The agent invocation was cancelled.
    #[error("agent invocation cancelled: {0}")]
    Cancelled(String),

    /// An ACP or `stream-json` protocol framing/schema error occurred.
    #[error("agent protocol error: {0}")]
    ProtocolError(String),

    /// Invalid runner, adapter, or request configuration.
    #[error("agent invalid configuration: {0}")]
    InvalidConfig(String),

    /// Underlying sandbox error (delegates `.code()` transparently).
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

impl AgentError {
    /// Construct a [`Self::RateLimited`] error.
    pub fn rate_limited(message: impl Into<String>, retry_after_ms: Option<u64>) -> Self {
        Self::RateLimited {
            message: message.into(),
            retry_after_ms,
        }
    }

    /// Construct a [`Self::TransportError`] error.
    pub fn transport_error(message: impl Into<String>, retry_after_ms: Option<u64>) -> Self {
        Self::TransportError {
            message: message.into(),
            retry_after_ms,
        }
    }

    /// Stable machine-readable error code shared across Rust and Node bindings.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "AGENT_RATE_LIMITED",
            Self::TransportError { .. } => "AGENT_TRANSPORT_ERROR",
            Self::AuthError(_) => "AGENT_AUTH_ERROR",
            Self::CliError(_) => "AGENT_CLI_ERROR",
            Self::Timeout(_) => "AGENT_TIMEOUT",
            Self::Cancelled(_) => "AGENT_CANCELLED",
            Self::ProtocolError(_) => "AGENT_PROTOCOL_ERROR",
            Self::InvalidConfig(_) => "AGENT_INVALID_CONFIG",
            Self::Sandbox(err) => err.code(),
        }
    }

    /// Optional retry-after hint in milliseconds for rate-limit and transport errors.
    pub const fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_ms, .. }
            | Self::TransportError { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            AgentError::rate_limited("429", Some(5_000)).code(),
            "AGENT_RATE_LIMITED"
        );
        assert_eq!(
            AgentError::rate_limited("429", Some(5_000)).retry_after_ms(),
            Some(5_000)
        );
        assert_eq!(
            AgentError::transport_error("503", None).code(),
            "AGENT_TRANSPORT_ERROR"
        );
        assert_eq!(
            AgentError::AuthError("401".into()).code(),
            "AGENT_AUTH_ERROR"
        );
        assert_eq!(
            AgentError::CliError("unknown flag".into()).code(),
            "AGENT_CLI_ERROR"
        );
        assert_eq!(
            AgentError::Timeout("inactivity".into()).code(),
            "AGENT_TIMEOUT"
        );
        assert_eq!(
            AgentError::Cancelled("user".into()).code(),
            "AGENT_CANCELLED"
        );
        assert_eq!(
            AgentError::ProtocolError("eof".into()).code(),
            "AGENT_PROTOCOL_ERROR"
        );
        assert_eq!(
            AgentError::InvalidConfig("no adapters".into()).code(),
            "AGENT_INVALID_CONFIG"
        );
        assert_eq!(
            AgentError::from(SandboxError::DriverUnavailable("none".into())).code(),
            "SANDBOX_DRIVER_UNAVAILABLE"
        );
    }
}
