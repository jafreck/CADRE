//! Structured error encoding across the `PyO3` FFI boundary.
//!
//! Every `SandboxError`, `WorkspaceError`, `GraphError`, and `AgentError` is
//! serialized with a deterministic `CADRE_ERROR:<json>` prefix inside a
//! `RuntimeError` so the Python SDK decodes typed `CadreError` subclasses
//! (`SandboxError`, `WorkspaceError`, `GraphError`, `AgentError`) with stable
//! `.code` strings and structured metadata.

use cadre_agent::AgentError;
use cadre_graph::GraphError;
use cadre_sandbox::SandboxError;
use cadre_workspace::WorkspaceError;
use pyo3::PyErr;
use pyo3::exceptions::PyRuntimeError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Prefix prepended to structured JSON error payloads encoded inside `PyErr`.
pub const CADRE_ERROR_PREFIX: &str = "CADRE_ERROR:";

/// Structured error payload transmitted across the Python FFI boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredErrorPayload {
    /// Subsystem domain (`"sandbox"`, `"workspace"`, `"graph"`, or `"agent"`).
    pub domain: String,
    /// Stable machine-readable error code (e.g. `"SANDBOX_POLICY_DENIED"`).
    pub code: String,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Optional structured error metadata (e.g. `command`, `exitCode`, `stderr`, `retryAfterMs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// Encode a [`StructuredErrorPayload`] into a `CADRE_ERROR:<json>` string.
pub fn format_structured_error(payload: &StructuredErrorPayload) -> String {
    match serde_json::to_string(payload) {
        Ok(json) => format!("{CADRE_ERROR_PREFIX}{json}"),
        Err(_) => format!("{}: {}", payload.code, payload.message),
    }
}

/// Build a [`StructuredErrorPayload`] from a [`SandboxError`].
pub fn sandbox_error_payload(err: &SandboxError) -> StructuredErrorPayload {
    StructuredErrorPayload {
        domain: "sandbox".to_owned(),
        code: err.code().to_owned(),
        message: err.to_string(),
        meta: None,
    }
}

/// Build a [`StructuredErrorPayload`] from a [`WorkspaceError`].
pub fn workspace_error_payload(err: &WorkspaceError) -> StructuredErrorPayload {
    let (domain, meta) = match err {
        WorkspaceError::GitFailed {
            command,
            exit_code,
            stderr,
        } => (
            "workspace",
            Some(serde_json::json!({
                "command": command,
                "exitCode": exit_code,
                "stderr": stderr,
            })),
        ),
        WorkspaceError::Sandbox(_) => ("sandbox", None),
        _ => ("workspace", None),
    };

    StructuredErrorPayload {
        domain: domain.to_owned(),
        code: err.code().to_owned(),
        message: err.to_string(),
        meta,
    }
}

/// Build a [`StructuredErrorPayload`] from an [`AgentError`].
pub fn agent_error_payload(err: &AgentError) -> StructuredErrorPayload {
    let (domain, meta) = match err {
        AgentError::Sandbox(_) => ("sandbox", None),
        AgentError::RateLimited { retry_after_ms, .. }
        | AgentError::TransportError { retry_after_ms, .. } => (
            "agent",
            retry_after_ms.map(|ms| serde_json::json!({ "retryAfterMs": ms })),
        ),
        _ => ("agent", None),
    };

    StructuredErrorPayload {
        domain: domain.to_owned(),
        code: err.code().to_owned(),
        message: err.to_string(),
        meta,
    }
}

/// Build a [`StructuredErrorPayload`] from a [`GraphError`].
pub fn graph_error_payload(err: &GraphError) -> StructuredErrorPayload {
    StructuredErrorPayload {
        domain: "graph".to_owned(),
        code: err.code().to_owned(),
        message: err.to_string(),
        meta: None,
    }
}

/// Convert a [`SandboxError`] into a structured [`PyErr`].
pub fn encode_sandbox_error(err: &SandboxError) -> PyErr {
    PyRuntimeError::new_err(format_structured_error(&sandbox_error_payload(err)))
}

/// Convert a [`WorkspaceError`] into a structured [`PyErr`].
pub fn encode_workspace_error(err: &WorkspaceError) -> PyErr {
    PyRuntimeError::new_err(format_structured_error(&workspace_error_payload(err)))
}

/// Convert a [`GraphError`] into a structured [`PyErr`].
pub fn encode_graph_error(err: &GraphError) -> PyErr {
    PyRuntimeError::new_err(format_structured_error(&graph_error_payload(err)))
}

/// Convert an [`AgentError`] into a structured [`PyErr`].
pub fn encode_agent_error(err: &AgentError) -> PyErr {
    PyRuntimeError::new_err(format_structured_error(&agent_error_payload(err)))
}
