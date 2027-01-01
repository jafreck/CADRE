//! Structured error encoding across the N-API boundary.
//!
//! N-API `napi::Error` only carries a status code and string message across async
//! rejections. To guarantee `.code` and structured metadata are never lost across
//! FFI, every `SandboxError` and `WorkspaceError` is serialized with a deterministic
//! `CADRE_ERROR:` prefix that `@cadre-dev/native` and the TypeScript facades decode
//! into typed `SandboxError` / `WorkspaceError` instances with genuine JS stack traces.

use cadre_agent::AgentError;
use cadre_graph::GraphError;
use cadre_sandbox::SandboxError;
use cadre_workspace::WorkspaceError;
use napi::{Error as NapiError, Status};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Prefix prepended to structured JSON error payloads encoded inside `napi::Error`.
pub const CADRE_ERROR_PREFIX: &str = "CADRE_ERROR:";

/// Structured error payload transmitted across N-API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredErrorPayload {
    /// Subsystem domain (`"sandbox"` or `"workspace"`).
    pub domain: String,
    /// Stable machine-readable error code (e.g. `"SANDBOX_POLICY_DENIED"`).
    pub code: String,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Optional structured error metadata (e.g. `command`, `exitCode`, `stderr`).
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

/// Convert an [`AgentError`] into an `napi::Error` preserving `.code` and metadata.
pub fn encode_agent_error(err: &AgentError) -> NapiError {
    NapiError::new(
        Status::GenericFailure,
        format_structured_error(&agent_error_payload(err)),
    )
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

/// Convert a [`GraphError`] into an `napi::Error` preserving `.code`.
pub fn encode_graph_error(err: &GraphError) -> NapiError {
    NapiError::new(
        Status::GenericFailure,
        format_structured_error(&graph_error_payload(err)),
    )
}

/// Convert a [`SandboxError`] into an `napi::Error` preserving `.code`.
pub fn encode_sandbox_error(err: &SandboxError) -> NapiError {
    NapiError::new(
        Status::GenericFailure,
        format_structured_error(&sandbox_error_payload(err)),
    )
}

/// Convert a [`WorkspaceError`] into an `napi::Error` preserving `.code` and metadata.
pub fn encode_workspace_error(err: &WorkspaceError) -> NapiError {
    NapiError::new(
        Status::GenericFailure,
        format_structured_error(&workspace_error_payload(err)),
    )
}

/// Parse a `CADRE_ERROR:<json>` message string back into a [`StructuredErrorPayload`].
#[cfg(test)]
pub fn decode_structured_error(raw: &str) -> Option<StructuredErrorPayload> {
    let json = raw.strip_prefix(CADRE_ERROR_PREFIX)?;
    serde_json::from_str(json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_errors_round_trip_with_stable_codes() {
        let cases = [
            (
                SandboxError::PolicyDenied("root grant".into()),
                "SANDBOX_POLICY_DENIED",
            ),
            (
                SandboxError::DriverUnavailable("no bwrap".into()),
                "SANDBOX_DRIVER_UNAVAILABLE",
            ),
            (SandboxError::Timeout("total".into()), "SANDBOX_TIMEOUT"),
            (
                SandboxError::Cancelled("aborted".into()),
                "SANDBOX_CANCELLED",
            ),
            (
                SandboxError::ProcessFailed("spawn".into()),
                "SANDBOX_PROCESS_FAILED",
            ),
            (
                SandboxError::HelperMissing("cadre-helper".into()),
                "SANDBOX_HELPER_MISSING",
            ),
        ];

        for (err, expected_code) in cases {
            let encoded = format_structured_error(&sandbox_error_payload(&err));
            assert!(encoded.starts_with(CADRE_ERROR_PREFIX));
            let decoded = decode_structured_error(&encoded).expect("valid JSON payload");
            assert_eq!(decoded.domain, "sandbox");
            assert_eq!(decoded.code, expected_code);
            assert_eq!(decoded.message, err.to_string());
            assert_eq!(decoded.meta, None);
        }
    }

    #[test]
    fn workspace_errors_preserve_codes_and_git_metadata() {
        let git_err = WorkspaceError::git_failed("git worktree add", Some(128), "fatal: bad ref");
        let encoded = format_structured_error(&workspace_error_payload(&git_err));
        let decoded = decode_structured_error(&encoded).expect("valid JSON payload");
        assert_eq!(decoded.domain, "workspace");
        assert_eq!(decoded.code, "WORKSPACE_GIT_FAILED");
        let meta = decoded.meta.expect("git metadata present");
        assert_eq!(meta["command"], "git worktree add");
        assert_eq!(meta["exitCode"], 128);
        assert_eq!(meta["stderr"], "fatal: bad ref");

        let tamper = WorkspaceError::TamperDetected(".git replaced".into());
        let tamper_decoded =
            decode_structured_error(&format_structured_error(&workspace_error_payload(&tamper)))
                .unwrap();
        assert_eq!(tamper_decoded.domain, "workspace");
        assert_eq!(tamper_decoded.code, "WORKSPACE_TAMPER_DETECTED");

        let wrapped_sandbox = WorkspaceError::from(SandboxError::Timeout("git hung".into()));
        let wrapped_decoded = decode_structured_error(&format_structured_error(
            &workspace_error_payload(&wrapped_sandbox),
        ))
        .unwrap();
        assert_eq!(wrapped_decoded.domain, "sandbox");
        assert_eq!(wrapped_decoded.code, "SANDBOX_TIMEOUT");
    }

    #[test]
    fn graph_errors_round_trip_with_stable_codes() {
        let cases = [
            (GraphError::Cycle("a, b".into()), "GRAPH_CYCLE"),
            (
                GraphError::InvalidDefinition("bad".into()),
                "GRAPH_INVALID_DEFINITION",
            ),
            (
                GraphError::DuplicateNode("dup".into()),
                "GRAPH_DUPLICATE_NODE",
            ),
            (
                GraphError::UnknownDependency("missing".into()),
                "GRAPH_UNKNOWN_DEPENDENCY",
            ),
            (GraphError::InvalidLane("gpu".into()), "GRAPH_INVALID_LANE"),
            (GraphError::InvalidSlots("0".into()), "GRAPH_INVALID_SLOTS"),
            (
                GraphError::InvalidSegment("..".into()),
                "GRAPH_INVALID_SEGMENT",
            ),
            (
                GraphError::CheckpointMismatch("v2".into()),
                "GRAPH_CHECKPOINT_MISMATCH",
            ),
            (
                GraphError::NonFiniteValue("NaN".into()),
                "GRAPH_NON_FINITE_VALUE",
            ),
            (
                GraphError::ConvergenceFailed("max".into()),
                "GRAPH_CONVERGENCE_FAILED",
            ),
            (GraphError::Timeout("50ms".into()), "GRAPH_TIMEOUT"),
            (GraphError::Cancelled("abort".into()), "GRAPH_CANCELLED"),
            (GraphError::NodeFailed("boom".into()), "GRAPH_NODE_FAILED"),
            (
                GraphError::EngineProtocol("proto".into()),
                "GRAPH_ENGINE_PROTOCOL",
            ),
        ];

        for (err, expected_code) in cases {
            let encoded = format_structured_error(&graph_error_payload(&err));
            assert!(encoded.starts_with(CADRE_ERROR_PREFIX));
            let decoded = decode_structured_error(&encoded).expect("valid JSON payload");
            assert_eq!(decoded.domain, "graph");
            assert_eq!(decoded.code, expected_code);
            assert_eq!(decoded.message, err.to_string());
        }
    }
}
