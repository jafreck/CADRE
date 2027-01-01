//! Typed error contracts for `cadre-graph` with stable machine-readable codes.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Convenience result alias for `cadre-graph`.
pub type GraphResult<T> = Result<T, GraphError>;

/// Errors returned by `cadre-graph` planning, lane pooling, checkpointing, and execution.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphError {
    /// A dependency cycle was detected in the DAG.
    #[error("{0}")]
    Cycle(String),

    /// The graph definition or policy configuration is structurally invalid.
    #[error("{0}")]
    InvalidDefinition(String),

    /// A duplicate node ID was encountered within the same scope.
    #[error("{0}")]
    DuplicateNode(String),

    /// A node declared a dependency on an unknown node ID within its scope.
    #[error("{0}")]
    UnknownDependency(String),

    /// An unknown or invalid concurrency lane was referenced.
    #[error("{0}")]
    InvalidLane(String),

    /// An invalid slot count or lane capacity was specified.
    #[error("{0}")]
    InvalidSlots(String),

    /// A graph ID, node ID, or path segment failed path-safety validation.
    #[error("{0}")]
    InvalidSegment(String),

    /// The supplied checkpoint is structurally incompatible with the graph definition.
    #[error("{0}")]
    CheckpointMismatch(String),

    /// A non-finite numeric value (`NaN`, `+inf`, `-inf`) or non-JSON value was encountered.
    #[error("{0}")]
    NonFiniteValue(String),

    /// A loop configured with `require_convergence` exhausted `max_iterations`.
    #[error("{0}")]
    ConvergenceFailed(String),

    /// A task or graph execution exceeded its configured timeout.
    #[error("{0}")]
    Timeout(String),

    /// Graph or slot execution was cancelled.
    #[error("{0}")]
    Cancelled(String),

    /// A graph node failed terminally.
    #[error("{0}")]
    NodeFailed(String),

    /// A host driver violated the `RunEngine` sans-I/O event protocol.
    #[error("{0}")]
    EngineProtocol(String),
}

impl GraphError {
    /// Stable machine-readable error code shared across Rust, Node, and Python bindings.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Cycle(_) => "GRAPH_CYCLE",
            Self::InvalidDefinition(_) => "GRAPH_INVALID_DEFINITION",
            Self::DuplicateNode(_) => "GRAPH_DUPLICATE_NODE",
            Self::UnknownDependency(_) => "GRAPH_UNKNOWN_DEPENDENCY",
            Self::InvalidLane(_) => "GRAPH_INVALID_LANE",
            Self::InvalidSlots(_) => "GRAPH_INVALID_SLOTS",
            Self::InvalidSegment(_) => "GRAPH_INVALID_SEGMENT",
            Self::CheckpointMismatch(_) => "GRAPH_CHECKPOINT_MISMATCH",
            Self::NonFiniteValue(_) => "GRAPH_NON_FINITE_VALUE",
            Self::ConvergenceFailed(_) => "GRAPH_CONVERGENCE_FAILED",
            Self::Timeout(_) => "GRAPH_TIMEOUT",
            Self::Cancelled(_) => "GRAPH_CANCELLED",
            Self::NodeFailed(_) => "GRAPH_NODE_FAILED",
            Self::EngineProtocol(_) => "GRAPH_ENGINE_PROTOCOL",
        }
    }
}

/// Structured diagnostic details for a failed node or composite barrier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureDetail {
    /// Stable error code (defaults to `"GRAPH_NODE_FAILED"`).
    pub code: String,
    /// Human-readable error message.
    pub message: String,
    /// Identifier of the graph containing the failing node.
    pub graph_id: String,
    /// Local node ID within its scope.
    pub node_id: String,
    /// Full slash-delimited execution path of the failing node.
    pub execution_path: String,
    /// Flattened child causes for composite barriers (`branch`, `loop`, `expand`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub causes: Vec<FailureDetail>,
}

impl FailureDetail {
    /// Create a leaf [`FailureDetail`] for a node failure.
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        graph_id: impl Into<String>,
        node_id: impl Into<String>,
        execution_path: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            graph_id: graph_id.into(),
            node_id: node_id.into(),
            execution_path: execution_path.into(),
            causes: Vec::new(),
        }
    }

    /// Attach child causes to this failure detail.
    #[must_use]
    pub fn with_causes(mut self, causes: Vec<FailureDetail>) -> Self {
        self.causes = causes;
        self
    }

    /// Convert this failure detail into the corresponding [`GraphError`].
    pub fn to_graph_error(&self) -> GraphError {
        match self.code.as_str() {
            "GRAPH_CONVERGENCE_FAILED" => GraphError::ConvergenceFailed(self.message.clone()),
            "GRAPH_TIMEOUT" => GraphError::Timeout(self.message.clone()),
            "GRAPH_CANCELLED" => GraphError::Cancelled(self.message.clone()),
            "GRAPH_CYCLE" => GraphError::Cycle(self.message.clone()),
            "GRAPH_INVALID_DEFINITION" => GraphError::InvalidDefinition(self.message.clone()),
            "GRAPH_DUPLICATE_NODE" => GraphError::DuplicateNode(self.message.clone()),
            "GRAPH_UNKNOWN_DEPENDENCY" => GraphError::UnknownDependency(self.message.clone()),
            "GRAPH_INVALID_LANE" => GraphError::InvalidLane(self.message.clone()),
            "GRAPH_INVALID_SLOTS" => GraphError::InvalidSlots(self.message.clone()),
            "GRAPH_INVALID_SEGMENT" => GraphError::InvalidSegment(self.message.clone()),
            "GRAPH_CHECKPOINT_MISMATCH" => GraphError::CheckpointMismatch(self.message.clone()),
            "GRAPH_NON_FINITE_VALUE" => GraphError::NonFiniteValue(self.message.clone()),
            "GRAPH_ENGINE_PROTOCOL" => GraphError::EngineProtocol(self.message.clone()),
            _ => GraphError::NodeFailed(self.message.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable_and_complete() {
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
                GraphError::ConvergenceFailed("exhausted".into()),
                "GRAPH_CONVERGENCE_FAILED",
            ),
            (GraphError::Timeout("500ms".into()), "GRAPH_TIMEOUT"),
            (GraphError::Cancelled("aborted".into()), "GRAPH_CANCELLED"),
            (GraphError::NodeFailed("boom".into()), "GRAPH_NODE_FAILED"),
            (
                GraphError::EngineProtocol("unexpected".into()),
                "GRAPH_ENGINE_PROTOCOL",
            ),
        ];

        for (err, expected) in cases {
            assert_eq!(err.code(), expected);
        }
    }

    #[test]
    fn failure_detail_maps_back_to_graph_error() {
        let detail = FailureDetail::new(
            "GRAPH_CONVERGENCE_FAILED",
            "Loop 'retry' exhausted",
            "g",
            "retry",
            "g/retry",
        );
        let err = detail.to_graph_error();
        assert_eq!(err.code(), "GRAPH_CONVERGENCE_FAILED");
        assert_eq!(err.to_string(), "Loop 'retry' exhausted");
    }
}
