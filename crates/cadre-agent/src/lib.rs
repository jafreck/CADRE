//! Generic ACP runner, tool policy evaluation, and rate-limit management for CADRE.

pub mod acp;
pub mod error;
pub mod log_sink;
pub mod rate_limit;
pub mod runner;
pub mod tool_policy;
pub mod transient;
pub mod types;
pub mod usage;

pub use error::{AgentError, AgentErrorCode, AgentErrorKind, Result};
pub use log_sink::FileLogSink;
pub use rate_limit::RateLimitGate;
pub use runner::AgentRunner;
pub use tool_policy::{PermissionOption, PolicyDecision, ToolCategory, select_permission_option};
pub use transient::{
    ClassifiedError, classify_process_error, classify_rpc_error, extract_retry_after_from_text,
    extract_retry_after_from_value,
};
pub use types::{
    AcpLaunchConfig, AgentEvent, AgentResponse, AgentRunRequest, McpServerSpec, ModelTokenUsage,
    TokenUsage, ToolCallSummary, ToolPolicy,
};
