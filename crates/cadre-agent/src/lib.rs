//! Generic ACP runner, tool policy evaluation, and rate-limit management for CADRE.

pub mod error;
pub mod tool_policy;
pub mod types;

pub use error::{AgentError, AgentErrorCode, AgentErrorKind, Result};
pub use tool_policy::{PermissionOption, PolicyDecision, ToolCategory, select_permission_option};
pub use types::{
    AcpLaunchConfig, AgentEvent, AgentResponse, AgentRunRequest, McpServerSpec, ModelTokenUsage,
    TokenUsage, ToolCallSummary, ToolPolicy,
};
