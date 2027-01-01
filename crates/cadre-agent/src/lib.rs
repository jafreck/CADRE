//! Layer 2 ACP-first agent runtime, launch profiles, and Claude `stream-json` fallback.

pub mod acp;
pub mod claude;
pub mod cost;
pub mod error;
pub mod log_sink;
pub mod profiles;
pub mod rate_limit;
pub mod runner;
pub mod transient;
pub mod types;
pub mod usage;

pub use acp::{AcpClient, AcpLaunchConfig, SystemPromptDelivery, evaluate_tool_permission};
pub use claude::{
    ClaudeAdapterOptions, ClaudeMcpConfigFormat, ClaudeOutputFormat, ClaudeParsedOutput,
    ClaudePromptTransport, ClaudeStreamJsonAdapter, ClaudeStreamParser, ParsedClaudeEnvelope,
    claude, parse_claude_json_envelope,
};
pub use profiles::{
    AntigravityAcpAdapter, AntigravityAuthResolver, AntigravityAuthSeed, AntigravityProfileOptions,
    AuthTokenResolver, CopilotAcpAdapter, CopilotProfileOptions, DeepSeekAcpAdapter,
    DeepSeekProfileOptions, GenericAcpAdapter, GenericAcpOptions, antigravity, copilot,
    decode_go_keyring_secret, deepseek, generic_acp,
};

pub use cost::{
    CostEstimate, CostEstimator, CostEstimatorConfig, DEFAULT_MODEL_PRICING_ENTRIES, ModelPricing,
    PricingUnit, UnknownModelCallback, default_model_pricing,
};
pub use error::AgentError;
pub use log_sink::{
    AgentLogHandle, AgentLogMetadata, AgentLogRecord, AgentLogSink, FileAgentLogHandle,
    FileAgentLogSink, format_agent_event,
};
pub use rate_limit::{
    RateLimitClock, RateLimitGate, RateLimitGateOptions, RateLimitGateState, RateLimitPolicy,
    RateLimitSleeper, SystemClock, TokioSleeper,
};
pub use runner::{AgentEventStream, AgentRunner, AgentRunnerOptions};
pub use transient::{
    ErrorClassification, TransientFailureDetail, classify_error_kind, is_transient_error_kind,
    parse_plain_text_token_usage, parse_retry_after_ms, parse_retry_after_ms_with_now,
};
pub use types::{
    AdapterRuntime, AgentAdapter, AgentCancelHandle, AgentEffort, AgentErrorDetail, AgentErrorKind,
    AgentEvent, AgentEventSender, AgentFilesystemPolicy, AgentRequest, AgentResponse,
    AgentRunStatus, AgentToolCallSummary, BoxAgentFuture, McpServerSpec, ModelTokenCounts,
    PreparedLaunch, RawStream, TokenUsage, ToolPolicy, UsageStatus, extract_mcp_loopback_ports,
};
pub use usage::{
    UsageEvidence, accumulate_turn_usage, build_token_usage, read_counters, read_fresh_aggregate,
};

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns the active agent crate version inside a `tracing` span.
#[tracing::instrument]
pub fn crate_version() -> &'static str {
    VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_version_matches_pkg_version() {
        assert_eq!(crate_version(), VERSION);
    }
}
