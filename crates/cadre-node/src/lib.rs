//! Node.js N-API v3 native bindings for CADRE core crates.

pub mod agent;
pub mod cancel;
pub mod error;
pub mod graph;
pub mod sandbox;
pub mod workspace;

use napi_derive::napi;

pub use agent::{
    NativeAgentRunner, NativeAgentStream, NativeCostEstimator, NativeFileAgentLogHandle,
    NativeFileAgentLogSink, NativeRateLimitGate, classify_agent_error,
    default_model_pricing_native, extract_mcp_loopback_ports_native, format_agent_event_native,
    parse_claude_json_envelope, parse_claude_stream_json_line, parse_retry_after_ms,
    prepare_agent_launch,
};
pub use cancel::NativeCancelToken;
pub use graph::{
    NativeDagNode, NativeDagPlanOptions, NativeLanePool, NativeLanePoolConfig, NativeLaneStats,
    NativeRunEngine, evaluate_retry_decision, invalidate_graph_checkpoint, is_valid_graph_segment,
    plan_dag, validate_graph_checkpoint,
};
pub use sandbox::{
    NativeConfinedChild, NativeConfinementCheckResult, NativeDockerDriverOptions,
    NativeDockerResourceLimits, NativeDockerUlimit, NativeExecRequest, NativeExecResult,
    NativeFsPolicy, NativeFsRule, NativeLoopbackListener, NativeNetworkPolicy, NativeProcessGroup,
    NativeSandbox, NativeSandboxCapabilities, NativeSandboxOptions, NativeSandboxOverrides,
    NativeScratchFile, NativeSpawnRequest, NativeTimeoutPolicy, NativeToolchainPreset,
    resolve_sandbox_helper_path, toolchain_preset_combine, toolchain_preset_macos_sdk,
    toolchain_preset_node, toolchain_preset_rust_cargo_offline, validate_docker_driver_options,
};
pub use workspace::{
    NativeCacheKeyInput, NativeCheckoutMode, NativeCloneOptions, NativeCloneOutcome,
    NativeCommitAuthor, NativeCowFs, NativeDisposeOptions, NativeGitWorkspace,
    NativeGitWorkspaceConfig, NativePruneOrphansOptions, NativeSeedApplyOptions, NativeSeedCache,
    NativeSeedPromoteOptions, NativeSeedSpec, NativeWorkspaceLease,
};

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Metadata describing the loaded native CADRE addon and linked core crates.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeInfo {
    /// Version of the `cadre-node` binding crate.
    pub version: String,
    /// Version of the linked `cadre-sandbox` crate.
    pub sandbox_version: String,
    /// Version of the linked `cadre-workspace` crate.
    pub workspace_version: String,
    /// Version of the linked `cadre-agent` crate.
    pub agent_version: String,
    /// Version of the linked `cadre-graph` crate.
    pub graph_version: String,
    /// Whether the Docker sandbox driver feature is compiled in.
    pub docker_enabled: bool,
}

/// Returns version and feature metadata for the loaded CADRE native addon.
#[napi]
pub fn native_info() -> NativeInfo {
    NativeInfo {
        version: VERSION.to_owned(),
        sandbox_version: cadre_sandbox::crate_version().to_owned(),
        workspace_version: cadre_workspace::crate_version().to_owned(),
        agent_version: cadre_agent::crate_version().to_owned(),
        graph_version: cadre_graph::crate_version().to_owned(),
        docker_enabled: cadre_sandbox::DOCKER_FEATURE_ENABLED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_info_reports_all_core_crates() {
        let info = native_info();
        assert_eq!(info.version, VERSION);
        assert_eq!(info.sandbox_version, cadre_sandbox::VERSION);
        assert_eq!(info.workspace_version, cadre_workspace::VERSION);
        assert_eq!(info.agent_version, cadre_agent::VERSION);
        assert_eq!(info.graph_version, cadre_graph::VERSION);
        assert!(info.docker_enabled);
    }
}
