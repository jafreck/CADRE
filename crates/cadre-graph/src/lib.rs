//! Layer 3 sans-I/O weighted DAG scheduler, `LanePool`, and `RunEngine` for CADRE.
//!
//! By default this crate has zero async runtime dependencies. Enable the optional
//! `tokio` feature for the ergonomic async driver.

pub mod checkpoint;
pub mod dag;
pub mod engine;
pub mod error;
pub mod lane_pool;
pub mod retry;
#[cfg(feature = "tokio")]
pub mod tokio_driver;
pub mod types;

pub use checkpoint::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointDecision, GraphCheckpoint, InvalidateCheckpointOptions,
    assert_valid_segment, invalidate_checkpoint, is_valid_segment,
    validate_checkpoint_compatibility, validate_finite_json,
};
pub use dag::{
    DagNode, DagNodeMetrics, DagPlan, DagPlanOptions, ExactDagAnalysis, ExactDecimal,
    analyze_weighted_dag, plan_dag,
};
pub use engine::{
    EngineAction, EngineEvent, EngineOptions, GraphEvent, LoopConditionKind, RunEngine, SkipReason,
};
pub use error::{FailureDetail, GraphError, GraphResult};
pub use lane_pool::{
    BatchSubmitResult, CancelWaiterResult, DEFAULT_LANE, ExactDecimalWire, LanePool,
    LanePoolConfig, LaneStats, LeaseId, SlotLease, SlotPriority, SlotRequest, SlotRequestOutcome,
    WaiterId, normalize_capacity_f64,
};
pub use retry::{
    BackoffStrategy, DEFAULT_BASE_DELAY_MS, DEFAULT_MAX_DELAY_MS, RetryDecision, RetryPolicy,
    RetryState,
};
pub use types::{
    BranchNodeDef, ExpandNodeDef, FailurePolicy, GraphDefinition, GraphRunStatus, LoopBodyDef,
    LoopNodeDef, LoopSummary, LoopTermination, NodeDef, NodeKind, NodeStatus, RunCondition,
    TaskNodeDef,
};

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether the optional `tokio` driver feature is enabled.
pub const TOKIO_FEATURE_ENABLED: bool = cfg!(feature = "tokio");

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
    fn version_and_feature_flag() {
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
