//! Core domain types and traits for ACP-first multi-backend agent execution.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use cadre_sandbox::{Sandbox, ScratchFile, TimeoutAxis, TimeoutPolicy};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use url::Url;

use crate::error::AgentError;

/// Semantic reasoning effort level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentEffort {
    /// Disable extended reasoning.
    None,
    /// Minimal reasoning effort.
    Minimal,
    /// Low reasoning effort.
    Low,
    /// Balanced/medium reasoning effort.
    Medium,
    /// High reasoning effort.
    High,
    /// Extra-high reasoning effort.
    Xhigh,
    /// Maximum reasoning effort.
    Max,
}

impl AgentEffort {
    /// Canonical lowercase wire representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Semantic capability policy enforced natively by ACP permission gating and CLI adapters.
///
/// Defaults allow all capabilities unless explicitly set to `false` or restricted via
/// `allow` / `deny`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPolicy {
    /// Allow shell/command execution tools (default: `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<bool>,
    /// Allow file write/edit/delete/move tools (default: `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<bool>,
    /// Allow subagent/task delegation tools (default: `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate: Option<bool>,
    /// Optional explicit tool allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Optional explicit tool denylist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<String>>,
}

impl ToolPolicy {
    /// Whether shell execution is permitted under this policy.
    pub fn shell_allowed(&self) -> bool {
        self.shell.unwrap_or(true)
    }

    /// Whether file write/edit/delete operations are permitted under this policy.
    pub fn write_allowed(&self) -> bool {
        self.write.unwrap_or(true)
    }

    /// Whether subagent/task delegation is permitted under this policy.
    pub fn delegate_allowed(&self) -> bool {
        self.delegate.unwrap_or(true)
    }
}

/// Normalized MCP server specification forwarded to ACP or CLI agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
pub enum McpServerSpec {
    /// Stdio-transport MCP server spawned by the agent.
    Stdio {
        /// Executable path or name.
        command: String,
        /// Optional command arguments.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        /// Optional environment variables for the MCP subprocess.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        /// Optional working directory for the MCP subprocess.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
    /// Streamable HTTP MCP server endpoint.
    Http {
        /// HTTP(S) URL for the MCP server.
        url: String,
        /// Optional HTTP headers attached to requests.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
}

/// Disjoint per-model token usage counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTokenCounts {
    /// Inclusive total input tokens (`fresh + cache_read + cache_write`).
    pub input: u64,
    /// Output / completion tokens.
    pub output: u64,
    /// Cached input tokens read from prompt cache (subset of `input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    /// Input tokens written to prompt cache (subset of `input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// Reasoning / thinking tokens when reported separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<u64>,
}

/// Completeness / provenance confidence for [`TokenUsage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageStatus {
    /// Complete structured counts from the backend.
    Complete,
    /// Partial structured counts (e.g. interrupted turn or missing sub-fields).
    Partial,
    /// Heuristic / plain-text estimated token count.
    Estimated,
}

/// Normalized token usage summary across ACP `PromptResponse.usage`, vendor `_meta`
/// receipts, and Claude `stream-json` result envelopes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    /// Inclusive total input tokens (`fresh_input + cache_read + cache_write`).
    pub input: u64,
    /// Uncached input tokens when reported distinctly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_input: Option<u64>,
    /// Output / completion tokens.
    pub output: u64,
    /// Cached input tokens read from prompt cache (subset of `input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    /// Input tokens written to prompt cache (subset of `input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// Reasoning / thinking tokens when reported separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<u64>,
    /// Total tokens processed (`input + output` unless explicitly reported higher).
    pub total: u64,
    /// Primary model identifier (e.g. `"gpt-5"`, `"claude-sonnet-4-6"`, `"mixed"`, `"unknown"`).
    pub model: String,
    /// Explicitly observed model reported by the backend (never echoed from request defaults).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_model: Option<String>,
    /// Disjoint per-model breakdown when multiple models or per-turn receipts contributed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_model: Option<BTreeMap<String, ModelTokenCounts>>,
    /// Provider-reported USD cost when available alongside usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Provenance completeness status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<UsageStatus>,
    /// Whether this usage came exclusively from structured protocol payloads (never plain-text fallback).
    #[serde(default)]
    pub structured_only: bool,
}

/// Classification of an agent error for retry / backoff decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentErrorKind {
    /// HTTP 429 / quota / throttling error.
    RateLimit,
    /// Transient HTTP 5xx / network / socket error.
    Transport,
    /// HTTP 401/403 / invalid token / unauthenticated error.
    Auth,
    /// CLI flag / argument / invocation error.
    Cli,
    /// Unclassified error.
    Unknown,
}

impl AgentErrorKind {
    /// Canonical kebab-case wire string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate-limit",
            Self::Transport => "transport",
            Self::Auth => "auth",
            Self::Cli => "cli",
            Self::Unknown => "unknown",
        }
    }
}

/// Structured error summary attached to a failed [`AgentResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentErrorDetail {
    /// Human-readable error diagnostic.
    pub message: String,
    /// Classified error category.
    pub kind: AgentErrorKind,
    /// Optional retry-after delay hint in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// Stable machine-readable error code when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// Raw stream identifier for [`AgentEvent::Raw`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RawStream {
    /// Process stdout.
    Stdout,
    /// Process stderr.
    Stderr,
}

/// Normalized live event emitted during an agent invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Assistant output text chunk or complete block.
    #[serde(rename_all = "camelCase")]
    Text {
        /// Text content.
        text: String,
        /// True when `text` is an incremental delta chunk.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delta: Option<bool>,
        /// Optional message identifier for coalescing chunks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    /// Model reasoning / thought chunk.
    Thinking {
        /// Reasoning text content.
        text: String,
    },
    /// Tool execution started.
    #[serde(rename_all = "camelCase")]
    ToolStart {
        /// Optional tool call identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        /// Tool name or title.
        name: String,
        /// Optional tool call arguments payload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Value>,
    },
    /// Tool execution completed.
    #[serde(rename_all = "camelCase")]
    ToolEnd {
        /// Optional tool call identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        /// Tool name or title.
        name: String,
        /// True when the tool completed without error.
        ok: bool,
        /// Optional error message if `ok == false`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Structured token usage update.
    Usage {
        /// Normalized token usage payload.
        usage: TokenUsage,
    },
    /// Non-fatal or terminal error reported on the event stream.
    #[serde(rename_all = "camelCase")]
    Error {
        /// Error message.
        message: String,
        /// Optional error classification.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<AgentErrorKind>,
        /// Optional retry-after delay hint in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
    /// Raw stdout/stderr line or chunk not otherwise parsed.
    Raw {
        /// Originating stream.
        stream: RawStream,
        /// Raw text chunk.
        text: String,
    },
}

impl AgentEvent {
    /// Returns `true` if this event represents meaningful forward progress that
    /// should reset the monotonic `progress` timeout axis on [`cadre_sandbox::ConfinedChild`].
    pub const fn is_progress_event(&self) -> bool {
        matches!(
            self,
            Self::Text { .. }
                | Self::Thinking { .. }
                | Self::ToolStart { .. }
                | Self::ToolEnd { .. }
        )
    }
}

/// Filesystem boundaries for an agent invocation enforced by `cadre-sandbox`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentFilesystemPolicy {
    /// Writable roots granted inside confinement (defaults to `[cwd]`; pass `Some(vec![])` for read-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable_roots: Option<Vec<PathBuf>>,
    /// Additional read-only roots granted inside OS confinement only (not forwarded via `--add-dir`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readable_roots: Vec<PathBuf>,
    /// Additional directories exposed to the agent (`additionalDirectories` / `--add-dir`) and granted RO.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_dirs: Vec<PathBuf>,
}

/// Request sent to an [`AgentAdapter`] via [`crate::runner::AgentRunner`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRequest {
    /// Named adapter registered on `AgentRunner` (falls back to `default_adapter`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// Optional caller-supplied invocation ID for logs and tracing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    /// Task prompt sent to the agent.
    pub prompt: String,
    /// Optional system / role instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Working directory for the agent invocation.
    pub cwd: PathBuf,
    /// Model override (adapter default used when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Semantic reasoning effort level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AgentEffort>,
    /// Semantic tool/capability restrictions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolPolicy>,
    /// Normalized MCP servers forwarded to the agent runtime.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_servers: BTreeMap<String, McpServerSpec>,
    /// Filesystem boundaries enforced by the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<AgentFilesystemPolicy>,
    /// Three-axis monotonic timeout configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutPolicy>,
    /// Extra environment variables for this invocation (`None` removes an inherited key).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Option<String>>,
    /// Opaque consumer metadata forwarded to logs and telemetry.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    /// Namespaced escape hatch for backend-specific knobs (e.g. `contextTier`, `builtInTools`, `strictMcpConfig`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_options: BTreeMap<String, Value>,
    /// When `true`, never fall back to heuristic plain-text token usage parsing.
    #[serde(default)]
    pub structured_usage_only: bool,
}

impl AgentRequest {
    /// Create a minimal request with the required `prompt` and `cwd`.
    pub fn new(prompt: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            adapter: None,
            invocation_id: None,
            prompt: prompt.into(),
            system_prompt: None,
            cwd: cwd.into(),
            model: None,
            effort: None,
            tools: None,
            mcp_servers: BTreeMap::new(),
            filesystem: None,
            timeout: None,
            env: BTreeMap::new(),
            tags: BTreeMap::new(),
            provider_options: BTreeMap::new(),
            structured_usage_only: false,
        }
    }
}

/// Terminal status of an agent invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentRunStatus {
    /// Completed successfully.
    Completed,
    /// Failed with a protocol, provider, or CLI error.
    Failed,
    /// Exceeded a monotonic timeout axis.
    TimedOut,
    /// Cooperatively cancelled.
    Cancelled,
}

impl AgentRunStatus {
    /// Canonical kebab-case string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::TimedOut => "timed-out",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Compact summary of one tool invocation observed during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolCallSummary {
    /// Tool name or title.
    pub name: String,
    /// True if the tool call succeeded.
    pub ok: bool,
}

/// Terminal response returned by an [`AgentAdapter`] and [`crate::runner::AgentRunner`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentResponse {
    /// `true` iff `status == AgentRunStatus::Completed`.
    pub ok: bool,
    /// Terminal lifecycle status.
    pub status: AgentRunStatus,
    /// Name of the adapter that executed this invocation.
    pub adapter: String,
    /// Model explicitly observed in backend output or usage receipts (`None` if unreported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Assistant terminal text output.
    pub text: String,
    /// Subprocess exit code (if available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Wall-clock execution duration in milliseconds.
    pub duration_ms: u64,
    /// Time spent waiting in pacing/rate-limit gates before launch, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_delay_ms: Option<u64>,
    /// Timeout axis that fired when `status == AgentRunStatus::TimedOut`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_axis: Option<TimeoutAxis>,
    /// Normalized token usage (if reported or estimated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Provider-reported or estimated USD cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Tool call execution summaries observed during the run.
    #[serde(default)]
    pub tool_calls: Vec<AgentToolCallSummary>,
    /// Structured failure detail when `!ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentErrorDetail>,
    /// Captured stderr tail.
    pub stderr: String,
    /// Optional raw stdout captured (primarily for non-ACP fallback adapters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stdout: Option<String>,
    /// Optional provider-specific metadata (e.g. `premiumRequests`, `sessionId`, `stopReason`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_meta: Option<BTreeMap<String, Value>>,
}

/// Prepared subprocess launch metadata exposed for host-side middleware (`wrapExec`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedLaunch {
    /// Adapter name.
    pub adapter: String,
    /// Executable command to launch inside `Sandbox::spawn()`.
    pub command: String,
    /// Command-line arguments.
    pub args: Vec<String>,
    /// Working directory.
    pub cwd: PathBuf,
    /// Loopback TCP ports automatically extracted from local HTTP MCP servers.
    #[serde(default)]
    pub allowed_loopback_ports: Vec<u16>,
    /// Whether arbitrary local loopback connections should be enabled (e.g. Antigravity embedded server).
    #[serde(default)]
    pub allow_local_loopback: bool,
    /// Environment overrides prepared for this invocation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Option<String>>,
    /// Writable roots to grant inside confinement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable_roots: Option<Vec<PathBuf>>,
    /// Merged read-only roots to grant inside confinement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readable_roots: Vec<PathBuf>,
    /// Scratch files seeded into the sandbox scratch `HOME` with `0o600` permissions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scratch_files: Vec<ScratchFile>,
    /// Effective timeout policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutPolicy>,
}

/// Asynchronous sender handle used by adapters to emit live [`AgentEvent`]s.
pub type AgentEventSender = mpsc::UnboundedSender<AgentEvent>;

/// Cancellation handle passed into [`AgentAdapter::invoke`] so callers (or host
/// `AbortSignal`s) can cooperatively trigger ACP `session/cancel` before SIGTERM.
#[derive(Debug, Clone)]
pub struct AgentCancelHandle {
    tx: Arc<tokio::sync::watch::Sender<Option<String>>>,
}

impl AgentCancelHandle {
    /// Create a new uncancelled handle and its receiver.
    pub fn new() -> (Self, tokio::sync::watch::Receiver<Option<String>>) {
        let (tx, rx) = tokio::sync::watch::channel(None);
        (Self { tx: Arc::new(tx) }, rx)
    }

    /// Trigger cooperative cancellation with an optional reason.
    ///
    /// Preserves the first cancellation reason if called multiple times.
    pub fn cancel(&self, reason: Option<String>) {
        let reason = reason.unwrap_or_else(|| "Agent invocation cancelled".to_owned());
        self.tx.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(reason);
                true
            }
        });
    }

    /// Check whether cancellation has already been requested.
    pub fn is_cancelled(&self) -> bool {
        self.tx.borrow().is_some()
    }

    /// Subscribe to cancellation notifications.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.tx.subscribe()
    }
}

impl Default for AgentCancelHandle {
    fn default() -> Self {
        Self::new().0
    }
}

/// Runtime context supplied by [`crate::runner::AgentRunner`] to an [`AgentAdapter`].
pub struct AdapterRuntime {
    /// Immutable sandbox used to spawn every agent subprocess.
    pub sandbox: Arc<Sandbox>,
    /// Loopback TCP ports extracted from local HTTP MCP servers in the request.
    pub mcp_loopback_ports: Vec<u16>,
    /// Live event sink channel.
    pub events: AgentEventSender,
    /// Cooperative cancellation receiver.
    pub cancel_rx: tokio::sync::watch::Receiver<Option<String>>,
}

impl fmt::Debug for AdapterRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdapterRuntime")
            .field("confined", &self.sandbox.confined())
            .field("mcp_loopback_ports", &self.mcp_loopback_ports)
            .finish_non_exhaustive()
    }
}

impl AdapterRuntime {
    /// Emit a live [`AgentEvent`] if any consumer is listening.
    pub fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event);
    }

    /// Returns `true` if cancellation has already been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel_rx.borrow().is_some()
    }
}

/// Boxed `Send` future returned by [`AgentAdapter`] methods.
pub type BoxAgentFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Uniform interface implemented by ACP adapters (`AcpAdapter` / built-in profiles)
/// and the `ClaudeStreamJsonAdapter` fallback.
pub trait AgentAdapter: Send + Sync + fmt::Debug {
    /// Stable adapter identifier (e.g. `"copilot"`, `"antigravity"`, `"deepseek"`, `"claude"`, `"acp"`).
    fn name(&self) -> &str;

    /// Optional default model configured on this adapter.
    fn default_model(&self) -> Option<&str> {
        None
    }

    /// Inspect the launch command, args, and confinement inputs that will be used
    /// for `request` without spawning a subprocess. Enables clean `wrapExec`
    /// composition in host facades.
    fn prepare_launch<'a>(
        &'a self,
        request: &'a AgentRequest,
        confined: bool,
    ) -> BoxAgentFuture<'a, Result<PreparedLaunch, AgentError>>;

    /// Execute `request` inside `runtime.sandbox`, streaming [`AgentEvent`]s to
    /// `runtime.events` and returning the terminal [`AgentResponse`].
    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
        runtime: AdapterRuntime,
    ) -> BoxAgentFuture<'a, Result<AgentResponse, AgentError>>;
}

/// Extract unique loopback TCP ports from local HTTP MCP servers (`127.0.0.1`,
/// `localhost`, `::1`, `[::1]`) so `cadre-sandbox` permits only those ports under
/// `NetworkPolicy::Online`.
pub fn extract_mcp_loopback_ports(mcp_servers: &BTreeMap<String, McpServerSpec>) -> Vec<u16> {
    let mut ports = BTreeSet::new();
    for spec in mcp_servers.values() {
        let McpServerSpec::Http { url, .. } = spec else {
            continue;
        };
        let Ok(parsed) = Url::parse(url) else {
            continue;
        };
        let Some(host) = parsed.host_str() else {
            continue;
        };
        let host_lower = host.to_ascii_lowercase();
        if !matches!(
            host_lower.as_str(),
            "127.0.0.1" | "localhost" | "::1" | "[::1]"
        ) {
            continue;
        }
        if let Some(port) = parsed.port_or_known_default()
            && port > 0
        {
            ports.insert(port);
        }
    }
    ports.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_events_match_spec() {
        assert!(
            AgentEvent::Text {
                text: "hi".into(),
                delta: None,
                message_id: None
            }
            .is_progress_event()
        );
        assert!(AgentEvent::Thinking { text: "hmm".into() }.is_progress_event());
        assert!(
            AgentEvent::ToolStart {
                call_id: None,
                name: "read".into(),
                args: None
            }
            .is_progress_event()
        );
        assert!(
            AgentEvent::ToolEnd {
                call_id: None,
                name: "read".into(),
                ok: true,
                error: None
            }
            .is_progress_event()
        );
        assert!(
            !AgentEvent::Usage {
                usage: TokenUsage::default()
            }
            .is_progress_event()
        );
        assert!(
            !AgentEvent::Error {
                message: "err".into(),
                kind: None,
                retry_after_ms: None
            }
            .is_progress_event()
        );
        assert!(
            !AgentEvent::Raw {
                stream: RawStream::Stderr,
                text: "warn".into()
            }
            .is_progress_event()
        );
    }

    #[test]
    fn extracts_loopback_ports_from_local_http_mcp_servers() {
        let mut servers = BTreeMap::new();
        servers.insert(
            "local-http".into(),
            McpServerSpec::Http {
                url: "http://127.0.0.1:4000/mcp".into(),
                headers: BTreeMap::new(),
            },
        );
        servers.insert(
            "localhost-default".into(),
            McpServerSpec::Http {
                url: "http://localhost/mcp".into(),
                headers: BTreeMap::new(),
            },
        );
        servers.insert(
            "ipv6-loopback".into(),
            McpServerSpec::Http {
                url: "https://[::1]:8443/mcp".into(),
                headers: BTreeMap::new(),
            },
        );
        servers.insert(
            "remote".into(),
            McpServerSpec::Http {
                url: "https://mcp.example.com:9000/mcp".into(),
                headers: BTreeMap::new(),
            },
        );
        servers.insert(
            "stdio".into(),
            McpServerSpec::Stdio {
                command: "node".into(),
                args: vec!["server.js".into()],
                env: BTreeMap::new(),
                cwd: None,
            },
        );
        servers.insert(
            "invalid".into(),
            McpServerSpec::Http {
                url: "not a url".into(),
                headers: BTreeMap::new(),
            },
        );

        assert_eq!(extract_mcp_loopback_ports(&servers), vec![80, 4000, 8443]);
    }
}
