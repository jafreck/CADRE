//! Layer 3 sans-I/O weighted DAG scheduler, `LanePool`, and `RunEngine` for CADRE.
//!
//! By default this crate has zero async runtime dependencies. Enable the optional
//! `tokio` feature for the ergonomic async driver.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether the optional `tokio` driver feature is enabled.
pub const TOKIO_FEATURE_ENABLED: bool = cfg!(feature = "tokio");

/// Errors returned by `cadre-graph` planning and execution state machines.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphError {
    /// A dependency cycle was detected in the DAG.
    #[error("graph cycle detected: {0}")]
    Cycle(String),

    /// The graph definition is structurally invalid.
    #[error("invalid graph definition: {0}")]
    InvalidDefinition(String),

    /// The supplied checkpoint is structurally incompatible with the graph definition.
    #[error("checkpoint mismatch: {0}")]
    CheckpointMismatch(String),

    /// Graph execution was cancelled.
    #[error("graph execution cancelled: {0}")]
    Cancelled(String),

    /// A graph node failed terminally.
    #[error("graph node failed: {0}")]
    NodeFailed(String),
}

impl GraphError {
    /// Stable machine-readable error code shared across bindings.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Cycle(_) => "GRAPH_CYCLE",
            Self::InvalidDefinition(_) => "GRAPH_INVALID_DEFINITION",
            Self::CheckpointMismatch(_) => "GRAPH_CHECKPOINT_MISMATCH",
            Self::Cancelled(_) => "GRAPH_CANCELLED",
            Self::NodeFailed(_) => "GRAPH_NODE_FAILED",
        }
    }
}

/// Returns the active graph crate version inside a `tracing` span.
#[tracing::instrument]
pub fn crate_version() -> &'static str {
    VERSION
}

/// Optional Tokio async runtime helpers enabled by the `tokio` feature.
#[cfg(feature = "tokio")]
pub mod runtime {
    /// Yields once to the active Tokio scheduler.
    pub async fn yield_once() {
        tokio::task::yield_now().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            GraphError::Cycle("a -> b -> a".into()).code(),
            "GRAPH_CYCLE"
        );
        assert_eq!(
            GraphError::InvalidDefinition("duplicate id".into()).code(),
            "GRAPH_INVALID_DEFINITION"
        );
        assert_eq!(
            GraphError::CheckpointMismatch("schema".into()).code(),
            "GRAPH_CHECKPOINT_MISMATCH"
        );
        assert_eq!(
            GraphError::Cancelled("abort".into()).code(),
            "GRAPH_CANCELLED"
        );
        assert_eq!(
            GraphError::NodeFailed("task-1".into()).code(),
            "GRAPH_NODE_FAILED"
        );
        assert_eq!(TOKIO_FEATURE_ENABLED, cfg!(feature = "tokio"));
        assert_eq!(crate_version(), VERSION);
    }

    #[cfg(feature = "tokio")]
    #[tokio::test(flavor = "current_thread")]
    async fn tokio_feature_compiles_and_runs() {
        runtime::yield_once().await;
        const { assert!(TOKIO_FEATURE_ENABLED) };
    }
}
