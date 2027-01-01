use std::fmt;

use cadre_sandbox::{SandboxError, SandboxErrorCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// High-level semantic error classification for agent invocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentErrorKind {
    Auth,
    RateLimit,
    Transport,
    Timeout,
    Cancelled,
    Protocol,
    Process,
    InvalidConfig,
    Unknown,
}

/// Structured error code for `cadre-agent` failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AgentErrorCode {
    Auth,
    RateLimit,
    Transport,
    Timeout,
    Cancelled,
    Protocol,
    Process,
    InvalidConfig,
    Io,
    Unknown,
}

impl From<AgentErrorKind> for AgentErrorCode {
    fn from(kind: AgentErrorKind) -> Self {
        match kind {
            AgentErrorKind::Auth => Self::Auth,
            AgentErrorKind::RateLimit => Self::RateLimit,
            AgentErrorKind::Transport => Self::Transport,
            AgentErrorKind::Timeout => Self::Timeout,
            AgentErrorKind::Cancelled => Self::Cancelled,
            AgentErrorKind::Protocol => Self::Protocol,
            AgentErrorKind::Process => Self::Process,
            AgentErrorKind::InvalidConfig => Self::InvalidConfig,
            AgentErrorKind::Unknown => Self::Unknown,
        }
    }
}

/// Structured error returned by `cadre-agent` operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentError {
    pub code: AgentErrorCode,
    pub kind: AgentErrorKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl AgentError {
    pub fn new(kind: AgentErrorKind, message: impl Into<String>) -> Self {
        Self {
            code: AgentErrorCode::from(kind),
            kind,
            message: message.into(),
            retry_after_ms: None,
            details: None,
        }
    }

    pub fn with_code(
        code: AgentErrorCode,
        kind: AgentErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            kind,
            message: message.into(),
            retry_after_ms: None,
            details: None,
        }
    }

    #[must_use]
    pub const fn with_retry_after_ms(mut self, retry_after_ms: Option<u64>) -> Self {
        self.retry_after_ms = retry_after_ms;
        self
    }

    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid_config(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::InvalidConfig, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Cancelled, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Timeout, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Protocol, message)
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Transport, message)
    }

    pub fn process(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Process, message)
    }

    pub fn io(context: impl Into<String>, err: &std::io::Error) -> Self {
        Self::with_code(
            AgentErrorCode::Io,
            AgentErrorKind::Transport,
            format!("{}: {err}", context.into()),
        )
        .with_details(serde_json::json!({
            "ioKind": format!("{:?}", err.kind()),
            "rawOsError": err.raw_os_error(),
        }))
    }
}

impl From<SandboxError> for AgentError {
    fn from(err: SandboxError) -> Self {
        let (code, kind) = match err.code {
            SandboxErrorCode::InvalidConfig
            | SandboxErrorCode::InvalidPath
            | SandboxErrorCode::PolicyViolation => {
                (AgentErrorCode::InvalidConfig, AgentErrorKind::InvalidConfig)
            }
            SandboxErrorCode::Timeout => (AgentErrorCode::Timeout, AgentErrorKind::Timeout),
            SandboxErrorCode::Cancelled => (AgentErrorCode::Cancelled, AgentErrorKind::Cancelled),
            SandboxErrorCode::Io => (AgentErrorCode::Io, AgentErrorKind::Transport),
            SandboxErrorCode::DriverUnavailable
            | SandboxErrorCode::SpawnFailed
            | SandboxErrorCode::VerifyFailed
            | SandboxErrorCode::DriverError => (AgentErrorCode::Process, AgentErrorKind::Process),
        };
        Self {
            code,
            kind,
            message: err.message,
            retry_after_ms: None,
            details: err.details,
        }
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}/{:?}] {}", self.code, self.kind, self.message)
    }
}

impl std::error::Error for AgentError {}

/// Result alias for `cadre-agent`.
pub type Result<T> = std::result::Result<T, AgentError>;
