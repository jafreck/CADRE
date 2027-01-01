use std::collections::BTreeMap;
use std::path::PathBuf;

use cadre_sandbox::{NetworkMode, SandboxConfig, TimeoutAxis, TimeoutPolicy};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AgentErrorKind;

/// Declarative tool permission policy evaluated deterministically in Rust.
///
/// Precedence (highest to lowest):
/// 1. `deny` list always wins.
/// 2. `read_only: true` strictly denies mutating (write/edit/delete) and shell/execute tools.
/// 3. Category toggles (`shell`, `write`, `delegate`) when explicitly `Some(false)`.
/// 4. Explicit `allow` list (when non-empty, only matching tools are permitted).
/// 5. Otherwise allowed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolPolicy {
    /// Permit or deny shell/command execution tools (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<bool>,
    /// Permit or deny filesystem write/edit/delete tools (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<bool>,
    /// Permit or deny subagent/task delegation tools (`None` = unconstrained).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate: Option<bool>,
    /// Strictly deny all mutating and shell/execute tools regardless of `allow` or toggles.
    #[serde(default)]
    pub read_only: bool,
    /// Optional allowlist of tool name/kind patterns (supports `*` wildcards).
    #[serde(default)]
    pub allow: Vec<String>,
    /// Denylist of tool name/kind patterns (supports `*` wildcards); always takes precedence.
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Specification for an MCP server forwarded to the ACP agent in `session/new`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum McpServerSpec {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

/// Launch configuration for a generic ACP-speaking agent executable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AcpLaunchConfig {
    /// Executable name (resolved via `PATH`) or absolute path.
    pub command: String,
    /// Arguments passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Additional environment variables merged into the confined child environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory passed to both the confined child and ACP `session/new`.
    pub cwd: PathBuf,
    /// Declarative tool permission policy evaluated in Rust for ACP permission requests.
    #[serde(default)]
    pub tool_policy: ToolPolicy,
    /// MCP servers attached to the ACP session via `session/new`.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerSpec>,
    /// Extra metadata entries merged into `session/new` `_meta`.
    #[serde(default)]
    pub session_meta: BTreeMap<String, Value>,
    /// Network policy for the confined ACP process.
    #[serde(default)]
    pub network: NetworkMode,
    /// Three-axis timeout policy plus termination and post-exit drain bounds.
    #[serde(default)]
    pub timeout: TimeoutPolicy,
    /// Additional read-only roots appended to `SandboxConfig.fs_policy.read_roots`.
    #[serde(default)]
    pub extra_read_roots: Vec<PathBuf>,
    /// Additional writable roots appended to `SandboxConfig.fs_policy.write_roots`.
    #[serde(default)]
    pub extra_write_roots: Vec<PathBuf>,
    /// Additional denied-write roots appended to `SandboxConfig.fs_policy.deny_write_roots`.
    #[serde(default)]
    pub deny_write_roots: Vec<PathBuf>,
    /// Optional path where normalized `AgentEvent` records are written directly as JSONL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_file: Option<PathBuf>,
    /// Optional shared cooldown bucket key enforced by `RateLimitGate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_key: Option<String>,
    /// Optional model identifier merged into `session/new` `_meta.model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning/effort hint merged into `session/new` `_meta.effort`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Optional system prompt merged into `session/new` `_meta.systemPrompt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

impl AcpLaunchConfig {
    /// Creates a minimal `AcpLaunchConfig` for `command` running in `cwd`.
    pub fn new(command: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: cwd.into(),
            tool_policy: ToolPolicy::default(),
            mcp_servers: Vec::new(),
            session_meta: BTreeMap::new(),
            network: NetworkMode::default(),
            timeout: TimeoutPolicy::default(),
            extra_read_roots: Vec::new(),
            extra_write_roots: Vec::new(),
            deny_write_roots: Vec::new(),
            log_file: None,
            rate_limit_key: None,
            model: None,
            effort: None,
            system_prompt: None,
        }
    }

    #[must_use]
    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn with_tool_policy(mut self, policy: ToolPolicy) -> Self {
        self.tool_policy = policy;
        self
    }

    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    #[must_use]
    pub fn with_effort(mut self, effort: impl Into<String>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    #[must_use]
    pub const fn with_network(mut self, network: NetworkMode) -> Self {
        self.network = network;
        self
    }

    #[must_use]
    pub const fn with_timeout(mut self, timeout: TimeoutPolicy) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_log_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.log_file = Some(path.into());
        self
    }

    #[must_use]
    pub fn with_rate_limit_key(mut self, key: impl Into<String>) -> Self {
        self.rate_limit_key = Some(key.into());
        self
    }
}

/// Top-level request for running a generic ACP agent inside a CADRE sandbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunRequest {
    /// Sandbox confinement configuration.
    pub sandbox: SandboxConfig,
    /// ACP executable launch, policy, timeout, and session configuration.
    pub acp_launch: AcpLaunchConfig,
    /// Prompt text delivered to ACP `session/prompt`.
    pub prompt: String,
    /// Optional caller-supplied correlation identifier included in JSONL logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
}

/// Token consumption totals for a single model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelTokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

/// Aggregated token usage across an agent invocation with optional per-model breakdown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_model: BTreeMap<String, ModelTokenUsage>,
}

/// Summary of a tool call observed during an ACP session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallSummary {
    pub call_id: String,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
}

/// Normalized streaming event emitted during an ACP invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AgentEvent {
    AssistantText {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolStart {
        call_id: String,
        tool_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
    },
    ToolEnd {
        call_id: String,
        tool_name: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<Value>,
    },
    PermissionDecision {
        tool_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        allowed: bool,
        reason: String,
    },
    Usage {
        usage: TokenUsage,
    },
    Error {
        kind: AgentErrorKind,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
    Raw {
        method: String,
        params: Value,
    },
}

impl AgentEvent {
    /// Returns `true` if this event constitutes semantic forward progress for the
    /// `progress_ms` timeout axis.
    pub const fn is_progress(&self) -> bool {
        matches!(
            self,
            Self::AssistantText { .. }
                | Self::Thinking { .. }
                | Self::ToolStart { .. }
                | Self::ToolEnd { .. }
                | Self::Usage { .. }
        )
    }
}

/// Final structured outcome returned by `AgentRunner`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentResponse {
    pub ok: bool,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub usage: TokenUsage,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallSummary>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<AgentErrorKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<TimeoutAxis>,
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub stderr: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemars::schema_for;

    #[test]
    fn wire_types_serialize_with_camel_case_tags() {
        let evt = AgentEvent::ToolStart {
            call_id: "call_1".to_string(),
            tool_name: "read_file".to_string(),
            kind: Some("read".to_string()),
            input: Some(serde_json::json!({"path": "Cargo.toml"})),
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["type"], "toolStart");
        assert_eq!(v["callId"], "call_1");
        assert_eq!(v["toolName"], "read_file");

        let mcp = McpServerSpec::Http {
            name: "docs".to_string(),
            url: "https://example.test/mcp".to_string(),
            headers: BTreeMap::from([("Authorization".to_string(), "Bearer tok".to_string())]),
        };
        let mv = serde_json::to_value(&mcp).unwrap();
        assert_eq!(mv["type"], "http");
        assert_eq!(mv["url"], "https://example.test/mcp");

        let launch = AcpLaunchConfig::new("agent", "/work").with_model("test-model");
        let lv = serde_json::to_value(&launch).unwrap();
        assert_eq!(lv["command"], "agent");
        assert_eq!(lv["model"], "test-model");
        assert!(lv["toolPolicy"].is_object());
    }

    #[test]
    fn json_schemas_generate_cleanly() {
        let s_req = serde_json::to_value(schema_for!(AgentRunRequest)).unwrap();
        assert!(s_req["properties"]["acpLaunch"].is_object());
        assert!(s_req["properties"]["sandbox"].is_object());

        let s_evt = serde_json::to_value(schema_for!(AgentEvent)).unwrap();
        assert!(s_evt["oneOf"].is_array() || s_evt["anyOf"].is_array());

        let s_resp = serde_json::to_value(schema_for!(AgentResponse)).unwrap();
        assert!(s_resp["properties"]["toolCalls"].is_object());
        assert!(s_resp["properties"]["retryAfterMs"].is_object());

        let s_pol = serde_json::to_value(schema_for!(ToolPolicy)).unwrap();
        assert!(s_pol["properties"]["readOnly"].is_object());
    }
}
