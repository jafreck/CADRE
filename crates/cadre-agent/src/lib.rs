//! Layer 2 ACP-first agent runtime, launch profiles, and Claude `stream-json` fallback.

pub mod error;
pub mod types;

pub use error::AgentError;
pub use types::{
    AdapterRuntime, AgentAdapter, AgentCancelHandle, AgentEffort, AgentErrorDetail, AgentErrorKind,
    AgentEvent, AgentEventSender, AgentFilesystemPolicy, AgentRequest, AgentResponse,
    AgentRunStatus, AgentToolCallSummary, BoxAgentFuture, McpServerSpec, ModelTokenCounts,
    PreparedLaunch, RawStream, TokenUsage, ToolPolicy, UsageStatus, extract_mcp_loopback_ports,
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
