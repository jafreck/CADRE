//! N-API v3 bindings for `cadre-agent`.
//!
//! Exposes `NativeAgentRunner`, pull-based `NativeAgentStream` (`nextEvent()` +
//! `cancel()` + `result()`), `NativeRateLimitGate`, `NativeCostEstimator`,
//! `NativeFileAgentLogSink`, `prepareAgentLaunch`, and pure parsing/classification
//! helpers with zero synchronous Rust->JS callbacks.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cadre_agent::{
    AgentAdapter, AgentCancelHandle, AgentError, AgentEvent, AgentEventStream, AgentRequest,
    AgentResponse, AgentRunner, AgentRunnerOptions, AntigravityProfileOptions,
    ClaudeAdapterOptions, ClaudeStreamJsonAdapter, ClaudeStreamParser, CopilotProfileOptions,
    CostEstimator, CostEstimatorConfig, DeepSeekProfileOptions, FileAgentLogHandle,
    FileAgentLogSink, GenericAcpOptions, McpServerSpec, ModelPricing, PreparedLaunch, PricingUnit,
    RateLimitGate, RateLimitGateOptions, RateLimitPolicy, TokenUsage, TransientFailureDetail,
    antigravity, classify_error_kind, copilot, deepseek, default_model_pricing,
    extract_mcp_loopback_ports, format_agent_event, generic_acp,
    parse_claude_json_envelope as rust_parse_claude_json_envelope,
    parse_retry_after_ms as rust_parse_retry_after_ms, parse_retry_after_ms_with_now,
};
use cadre_sandbox::TimeoutPolicy;
use napi_derive::napi;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::cancel::NativeCancelToken;
use crate::error::encode_agent_error;
use crate::sandbox::NativeSandbox;

// ============================================================================
// Wire conversion helpers
// ============================================================================

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn parse_non_neg_u64(val: f64, field: &str) -> Result<u64, AgentError> {
    if !val.is_finite() || val < 0.0 || val > u64::MAX as f64 {
        return Err(AgentError::InvalidConfig(format!(
            "{field} must be a finite non-negative number (received {val})"
        )));
    }
    Ok(val.round() as u64)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)]
struct WireTimeoutPolicy {
    total_ms: Option<f64>,
    inactivity_ms: Option<f64>,
    progress_ms: Option<f64>,
}

fn parse_wire_timeout(val: &Value) -> Result<Option<TimeoutPolicy>, AgentError> {
    if val.is_null() {
        return Ok(None);
    }
    let raw: WireTimeoutPolicy = serde_json::from_value(val.clone())
        .map_err(|e| AgentError::InvalidConfig(format!("invalid timeout policy: {e}")))?;
    let to_dur = |opt: Option<f64>, name: &str| -> Result<Option<Duration>, AgentError> {
        match opt {
            None => Ok(None),
            Some(ms) => Ok(Some(Duration::from_millis(parse_non_neg_u64(ms, name)?))),
        }
    };
    Ok(Some(TimeoutPolicy {
        total: to_dur(raw.total_ms, "timeout.totalMs")?,
        inactivity: to_dur(raw.inactivity_ms, "timeout.inactivityMs")?,
        progress: to_dur(raw.progress_ms, "timeout.progressMs")?,
    }))
}

fn parse_agent_request(mut raw: Value) -> Result<AgentRequest, AgentError> {
    // Support JS-style timeout `{ totalMs, inactivityMs, progressMs }` seamlessly.
    let timeout_override = if let Some(obj) = raw.as_object_mut() {
        obj.remove("timeout")
            .map(|v| parse_wire_timeout(&v))
            .transpose()?
            .flatten()
    } else {
        None
    };

    let mut req: AgentRequest = serde_json::from_value(raw)
        .map_err(|e| AgentError::InvalidConfig(format!("invalid AgentRequest payload: {e}")))?;
    if timeout_override.is_some() {
        req.timeout = timeout_override;
    }
    Ok(req)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireAdapterSpec {
    name: Option<String>,
    kind: String,
    #[serde(default)]
    options: Value,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireCopilotOptions {
    cli_command: Option<String>,
    model: Option<String>,
    effort: Option<cadre_agent::AgentEffort>,
    context_tier: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    no_custom_instructions: bool,
    #[serde(default)]
    disable_builtin_mcps: bool,
    tools: Option<Vec<String>>,
    #[serde(default)]
    structured_usage_only: bool,
    #[serde(default)]
    extra_args: Vec<String>,
    auth_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireAntigravityOptions {
    cli_command: Option<String>,
    model: Option<String>,
    effort: Option<cadre_agent::AgentEffort>,
    context_tier: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    structured_usage_only: bool,
    #[serde(default)]
    extra_args: Vec<String>,
    auth_seed: Option<cadre_agent::AntigravityAuthSeed>,
}

fn build_adapter_from_spec(
    spec: WireAdapterSpec,
) -> Result<(String, Arc<dyn AgentAdapter>), AgentError> {
    let opts_val = if spec.options.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        spec.options
    };

    match spec.kind.to_ascii_lowercase().as_str() {
        "acp" | "generic" | "generic-acp" => {
            let mut opts: GenericAcpOptions = serde_json::from_value(opts_val).map_err(|e| {
                AgentError::InvalidConfig(format!("invalid generic ACP options: {e}"))
            })?;
            if opts.name.is_none() {
                opts.name.clone_from(&spec.name);
            }
            let adapter = generic_acp(opts)?;
            let key = spec.name.unwrap_or_else(|| adapter.name().to_owned());
            Ok((key, Arc::new(adapter)))
        }
        "copilot" => {
            let wire: WireCopilotOptions = serde_json::from_value(opts_val)
                .map_err(|e| AgentError::InvalidConfig(format!("invalid copilot options: {e}")))?;
            let resolve_auth_token = wire.auth_token.map(|tok| {
                let resolver: cadre_agent::AuthTokenResolver = Arc::new(move || {
                    let t = tok.clone();
                    Box::pin(async move { Some(t) })
                });
                resolver
            });
            let adapter = copilot(CopilotProfileOptions {
                cli_command: wire.cli_command,
                model: wire.model,
                effort: wire.effort,
                context_tier: wire.context_tier,
                timeout_ms: wire.timeout_ms,
                no_custom_instructions: wire.no_custom_instructions,
                disable_builtin_mcps: wire.disable_builtin_mcps,
                tools: wire.tools,
                structured_usage_only: wire.structured_usage_only,
                extra_args: wire.extra_args,
                resolve_auth_token,
            });
            let key = spec.name.unwrap_or_else(|| "copilot".to_owned());
            Ok((key, Arc::new(adapter)))
        }
        "antigravity" | "agy" => {
            let wire: WireAntigravityOptions = serde_json::from_value(opts_val).map_err(|e| {
                AgentError::InvalidConfig(format!("invalid antigravity options: {e}"))
            })?;
            let resolve_auth = wire.auth_seed.map(|seed| {
                let resolver: cadre_agent::AntigravityAuthResolver = Arc::new(move || {
                    let s = seed.clone();
                    Box::pin(async move { Some(s) })
                });
                resolver
            });
            let adapter = antigravity(AntigravityProfileOptions {
                cli_command: wire.cli_command,
                model: wire.model,
                effort: wire.effort,
                context_tier: wire.context_tier,
                timeout_ms: wire.timeout_ms,
                structured_usage_only: wire.structured_usage_only,
                extra_args: wire.extra_args,
                resolve_auth,
            });
            let key = spec.name.unwrap_or_else(|| "antigravity".to_owned());
            Ok((key, Arc::new(adapter)))
        }
        "deepseek" | "dsh" => {
            let opts: DeepSeekProfileOptions = serde_json::from_value(opts_val)
                .map_err(|e| AgentError::InvalidConfig(format!("invalid deepseek options: {e}")))?;
            let adapter = deepseek(opts);
            let key = spec.name.unwrap_or_else(|| "deepseek".to_owned());
            Ok((key, Arc::new(adapter)))
        }
        "claude" | "claude-code" => {
            let opts: ClaudeAdapterOptions = serde_json::from_value(opts_val)
                .map_err(|e| AgentError::InvalidConfig(format!("invalid claude options: {e}")))?;
            let adapter = ClaudeStreamJsonAdapter::new(opts);
            let key = spec.name.unwrap_or_else(|| "claude".to_owned());
            Ok((key, Arc::new(adapter)))
        }
        other => Err(AgentError::InvalidConfig(format!(
            "unsupported adapter kind \"{other}\"; expected one of: acp, copilot, antigravity, deepseek, claude"
        ))),
    }
}

const REDACTED_ENV_VALUE: &str = "[REDACTED]";

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ["TOKEN", "API_KEY", "SECRET", "KEY", "AUTH", "PASSWORD"]
        .iter()
        .any(|needle| upper.contains(needle))
}

/// JS-safe summary view of [`PreparedLaunch`] returned to `wrapExec` middleware
/// and `prepareAgentLaunch`. Omits `scratch_files` (which may contain raw OAuth
/// token JSON) and redacts sensitive environment values so logging `ctx.prepared`
/// cannot leak credentials.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PreparedLaunchSummary {
    adapter: String,
    command: String,
    args: Vec<String>,
    cwd: PathBuf,
    allowed_loopback_ports: Vec<u16>,
    allow_local_loopback: bool,
    env: BTreeMap<String, Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    writable_roots: Option<Vec<PathBuf>>,
    readable_roots: Vec<PathBuf>,
}

impl From<PreparedLaunch> for PreparedLaunchSummary {
    fn from(launch: PreparedLaunch) -> Self {
        let env = launch
            .env
            .into_iter()
            .map(|(k, v)| {
                let redacted = match v {
                    Some(_) if is_sensitive_env_key(&k) => Some(REDACTED_ENV_VALUE.to_owned()),
                    other => other,
                };
                (k, redacted)
            })
            .collect();
        Self {
            adapter: launch.adapter,
            command: launch.command,
            args: launch.args,
            cwd: launch.cwd,
            allowed_loopback_ports: launch.allowed_loopback_ports,
            allow_local_loopback: launch.allow_local_loopback,
            env,
            writable_roots: launch.writable_roots,
            readable_roots: launch.readable_roots,
        }
    }
}

fn to_json_value<T: serde::Serialize>(val: &T) -> napi::Result<Value> {
    serde_json::to_value(val).map_err(|e| {
        encode_agent_error(&AgentError::ProtocolError(format!(
            "failed to serialize agent payload: {e}"
        )))
    })
}

// ============================================================================
// NativeRateLimitGate
// ============================================================================

/// Shared or per-adapter backoff pause coordinator backed by Rust `cadre-agent`.
#[napi]
#[derive(Debug, Clone)]
pub struct NativeRateLimitGate {
    inner: Arc<RateLimitGate>,
}

impl NativeRateLimitGate {
    pub(crate) fn from_arc(inner: Arc<RateLimitGate>) -> Self {
        Self { inner }
    }

    pub(crate) fn clone_arc(&self) -> Arc<RateLimitGate> {
        Arc::clone(&self.inner)
    }
}

#[napi]
impl NativeRateLimitGate {
    /// Construct a new [`NativeRateLimitGate`] with optional JSON options.
    #[napi(constructor)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(options: Option<Value>) -> napi::Result<Self> {
        let rust_opts = match options {
            None | Some(Value::Null) => RateLimitGateOptions::default(),
            Some(v) => serde_json::from_value(v).map_err(|e| {
                encode_agent_error(&AgentError::InvalidConfig(format!(
                    "invalid RateLimitGateOptions: {e}"
                )))
            })?,
        };
        let gate = RateLimitGate::new(rust_opts).map_err(|e| encode_agent_error(&e))?;
        Ok(Self {
            inner: Arc::new(gate),
        })
    }

    /// Wait until any active pause expires, returning total milliseconds waited.
    #[napi]
    pub async fn wait_if_paused(
        &self,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<f64> {
        let cancel_rx = cancel_token.map(|tok| {
            let (handle, rx) = AgentCancelHandle::new();
            tok.attach_agent_handle(handle);
            rx
        });
        let waited = self
            .inner
            .wait_if_paused(cancel_rx)
            .await
            .map_err(|e| encode_agent_error(&e))?;
        #[allow(clippy::cast_precision_loss)]
        Ok(waited as f64)
    }

    /// Record a rate-limit failure (`429`) and return the applied delay in milliseconds.
    #[napi]
    pub fn record_rate_limit(&self, retry_after_ms: Option<f64>) -> napi::Result<f64> {
        let hint = match retry_after_ms {
            Some(ms) if ms.is_finite() && ms > 0.0 => {
                Some(parse_non_neg_u64(ms, "retryAfterMs").map_err(|e| encode_agent_error(&e))?)
            }
            _ => None,
        };
        #[allow(clippy::cast_precision_loss)]
        Ok(self.inner.record_rate_limit(hint) as f64)
    }

    /// Record a transport failure (`502`/`503`/`504`) and return the applied delay in milliseconds.
    #[napi]
    pub fn record_transport_failure(&self, retry_after_ms: Option<f64>) -> napi::Result<f64> {
        let hint = match retry_after_ms {
            Some(ms) if ms.is_finite() && ms > 0.0 => {
                Some(parse_non_neg_u64(ms, "retryAfterMs").map_err(|e| encode_agent_error(&e))?)
            }
            _ => None,
        };
        #[allow(clippy::cast_precision_loss)]
        Ok(self.inner.record_transport_failure(hint) as f64)
    }

    /// Reset consecutive failure counters after a successful invocation.
    #[napi]
    pub fn record_success(&self) {
        self.inner.record_success();
    }

    /// Whether the gate is currently paused.
    #[napi]
    pub fn is_paused(&self) -> bool {
        self.inner.is_paused()
    }

    /// Remaining pause duration in milliseconds.
    #[napi]
    pub fn remaining_pause_ms(&self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        {
            self.inner.remaining_pause_ms() as f64
        }
    }

    /// Snapshot of current gate state.
    #[napi]
    pub fn state(&self) -> napi::Result<Value> {
        to_json_value(&self.inner.state())
    }

    /// Clear any active pause and reset all failure counters.
    #[napi]
    pub fn reset(&self) {
        self.inner.reset();
    }
}

// ============================================================================
// NativeCostEstimator
// ============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireCostConfig {
    models: Option<BTreeMap<String, ModelPricing>>,
    cost_overrides: Option<BTreeMap<String, ModelPricing>>,
    #[serde(default)]
    pricing_unit: PricingUnit,
    cache_discount: Option<f64>,
    cache_write_multiplier: Option<f64>,
}

/// Prompt-cache-aware token cost estimator backed by Rust `cadre-agent`.
#[napi]
#[derive(Debug, Clone)]
pub struct NativeCostEstimator {
    inner: Arc<CostEstimator>,
}

impl NativeCostEstimator {
    pub(crate) fn clone_arc(&self) -> Arc<CostEstimator> {
        Arc::clone(&self.inner)
    }
}

#[napi]
impl NativeCostEstimator {
    /// Construct a new [`NativeCostEstimator`] with optional JSON configuration.
    #[napi(constructor)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(config: Option<Value>) -> napi::Result<Self> {
        let rust_cfg = match config {
            None | Some(Value::Null) => CostEstimatorConfig::default(),
            Some(v) => {
                let wire: WireCostConfig = serde_json::from_value(v).map_err(|e| {
                    encode_agent_error(&AgentError::InvalidConfig(format!(
                        "invalid CostEstimatorConfig: {e}"
                    )))
                })?;
                CostEstimatorConfig {
                    models: wire.models,
                    cost_overrides: wire.cost_overrides,
                    pricing_unit: wire.pricing_unit,
                    cache_discount: wire.cache_discount,
                    cache_write_multiplier: wire.cache_write_multiplier,
                    on_unknown_model: None,
                }
            }
        };
        Ok(Self {
            inner: Arc::new(CostEstimator::new(rust_cfg)),
        })
    }

    /// Estimate USD cost from raw token counts.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn estimate(
        &self,
        input_tokens: f64,
        output_tokens: f64,
        model: Option<String>,
        cached_input_tokens: Option<f64>,
        cache_write_tokens: Option<f64>,
    ) -> napi::Result<Value> {
        let inp =
            parse_non_neg_u64(input_tokens, "inputTokens").map_err(|e| encode_agent_error(&e))?;
        let out =
            parse_non_neg_u64(output_tokens, "outputTokens").map_err(|e| encode_agent_error(&e))?;
        let cached = match cached_input_tokens {
            Some(v) => {
                parse_non_neg_u64(v, "cachedInputTokens").map_err(|e| encode_agent_error(&e))?
            }
            None => 0,
        };
        let write = match cache_write_tokens {
            Some(v) => {
                parse_non_neg_u64(v, "cacheWriteTokens").map_err(|e| encode_agent_error(&e))?
            }
            None => 0,
        };
        let est = self
            .inner
            .estimate(inp, out, model.as_deref(), cached, write);
        to_json_value(&est)
    }

    /// Estimate USD cost from a normalized `TokenUsage` JSON object.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn estimate_usage(&self, usage: Value) -> napi::Result<Value> {
        let parsed: TokenUsage = serde_json::from_value(usage).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid TokenUsage payload: {e}"
            )))
        })?;
        to_json_value(&self.inner.estimate_usage(&parsed))
    }

    /// Format a USD value with 4 decimal places (`$0.0123`).
    #[napi]
    pub fn format_usd(cost: f64) -> String {
        CostEstimator::format_usd(cost)
    }
}

// ============================================================================
// NativeFileAgentLogSink & NativeFileAgentLogHandle
// ============================================================================

/// Active per-invocation log handle produced by [`NativeFileAgentLogSink::start`].
#[napi]
#[derive(Debug)]
pub struct NativeFileAgentLogHandle {
    inner: Arc<FileAgentLogHandle>,
}

#[napi]
impl NativeFileAgentLogHandle {
    /// Record one normalized `AgentEvent` JSON payload.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn on_event(&self, event: Value) -> napi::Result<()> {
        let parsed: AgentEvent = serde_json::from_value(event).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid AgentEvent payload: {e}"
            )))
        })?;
        cadre_agent::AgentLogHandle::on_event(self.inner.as_ref(), &parsed).await;
        Ok(())
    }

    /// Flush buffered log and JSONL writes to disk.
    #[napi]
    pub async fn flush(&self) -> napi::Result<()> {
        self.inner.flush_buffers().await;
        Ok(())
    }

    /// Finalize metadata, flush buffers, and close underlying file handles.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn close(&self, response: Option<Value>, error: Option<String>) -> napi::Result<()> {
        let parsed_resp: Option<AgentResponse> = match response {
            None | Some(Value::Null) => None,
            Some(v) => Some(serde_json::from_value(v).map_err(|e| {
                encode_agent_error(&AgentError::InvalidConfig(format!(
                    "invalid AgentResponse payload: {e}"
                )))
            })?),
        };
        self.inner
            .finish(parsed_resp.as_ref(), error.as_deref())
            .await;
        Ok(())
    }
}

/// Async buffered JSONL & formatted-text file log sink backed by Rust `cadre-agent`.
#[napi]
#[derive(Debug, Clone)]
pub struct NativeFileAgentLogSink {
    inner: Arc<FileAgentLogSink>,
}

impl NativeFileAgentLogSink {
    pub(crate) fn clone_arc(&self) -> Arc<FileAgentLogSink> {
        Arc::clone(&self.inner)
    }
}

#[napi]
impl NativeFileAgentLogSink {
    /// Create a new [`NativeFileAgentLogSink`] targeting `log_dir`.
    #[napi(constructor)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(log_dir: String) -> Self {
        Self {
            inner: Arc::new(FileAgentLogSink::new(PathBuf::from(log_dir))),
        }
    }

    /// Directory where log files are written.
    #[napi(getter)]
    pub fn log_dir(&self) -> String {
        self.inner.log_dir().to_string_lossy().into_owned()
    }

    /// Start logging for one invocation and return a [`NativeFileAgentLogHandle`].
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn start(
        &self,
        invocation_id: String,
        adapter: String,
        model: Option<String>,
        tags: Option<Value>,
    ) -> napi::Result<NativeFileAgentLogHandle> {
        let parsed_tags: BTreeMap<String, String> = match tags {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(v) => serde_json::from_value(v).map_err(|e| {
                encode_agent_error(&AgentError::InvalidConfig(format!("invalid log tags: {e}")))
            })?,
        };
        let handle = self
            .inner
            .start_handle(&invocation_id, &adapter, model.as_deref(), parsed_tags)
            .await;
        Ok(NativeFileAgentLogHandle {
            inner: Arc::new(handle),
        })
    }
}

// ============================================================================
// NativeAgentStream & NativeAgentRunner
// ============================================================================

/// Pull-based streaming handle returned by [`NativeAgentRunner::stream`].
///
/// Enables idiomatic `AsyncIterable<AgentEvent>` in TypeScript with zero
/// synchronous Rust->JS callbacks.
#[napi]
#[derive(Debug)]
pub struct NativeAgentStream {
    inner: Arc<AsyncMutex<Option<AgentEventStream>>>,
    cancel_handle: AgentCancelHandle,
}

#[napi]
impl NativeAgentStream {
    /// Pull the next live `AgentEvent` JSON payload, or `null` when the stream ends.
    #[napi]
    pub async fn next_event(&self) -> napi::Result<Option<Value>> {
        let mut guard = self.inner.lock().await;
        let Some(stream) = guard.as_mut() else {
            return Ok(None);
        };
        match stream.next_event().await {
            Some(ev) => Ok(Some(to_json_value(&ev)?)),
            None => Ok(None),
        }
    }

    /// Trigger cooperative cancellation (sends ACP `session/cancel` before SIGTERM).
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn cancel(&self, reason: Option<String>) {
        self.cancel_handle.cancel(reason);
    }

    /// Await the final `AgentResponse` JSON payload.
    #[napi]
    pub async fn result(&self) -> napi::Result<Value> {
        let stream = {
            let mut guard = self.inner.lock().await;
            guard.take().ok_or_else(|| {
                encode_agent_error(&AgentError::ProtocolError(
                    "NativeAgentStream result already consumed".to_owned(),
                ))
            })?
        };
        let response = stream.finish().await.map_err(|e| encode_agent_error(&e))?;
        to_json_value(&response)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireRunnerConfig {
    adapters: Vec<WireAdapterSpec>,
    default_adapter: Option<String>,
    rate_limit_policy: Option<String>,
    #[serde(default)]
    invocation_delay_ms: u64,
}

/// Multi-adapter ACP-first agent runner backed by Rust `cadre-agent` + `cadre-sandbox`.
#[napi]
#[derive(Debug)]
pub struct NativeAgentRunner {
    inner: Arc<AgentRunner>,
}

#[napi]
impl NativeAgentRunner {
    /// Construct a new [`NativeAgentRunner`] attached to an immutable [`NativeSandbox`].
    #[napi(constructor)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        config: Value,
        sandbox: &NativeSandbox,
        shared_gate: Option<&NativeRateLimitGate>,
        log_sink: Option<&NativeFileAgentLogSink>,
        cost_estimator: Option<&NativeCostEstimator>,
        explicit_gates: Option<HashMap<String, &NativeRateLimitGate>>,
    ) -> napi::Result<Self> {
        let wire: WireRunnerConfig = serde_json::from_value(config).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid AgentRunner config: {e}"
            )))
        })?;

        let mut adapters = BTreeMap::new();
        for spec in wire.adapters {
            let (name, adapter) =
                build_adapter_from_spec(spec).map_err(|e| encode_agent_error(&e))?;
            adapters.insert(name, adapter);
        }

        let rate_limit_policy = if let Some(gate) = shared_gate {
            RateLimitPolicy::Shared(gate.clone_arc())
        } else if let Some(map) = explicit_gates {
            let gates = map
                .into_iter()
                .map(|(name, gate)| (name, gate.clone_arc()))
                .collect();
            RateLimitPolicy::ExplicitMap(gates)
        } else {
            match wire.rate_limit_policy.as_deref() {
                None | Some("per-adapter") => RateLimitPolicy::PerAdapter,
                Some("none") => RateLimitPolicy::None,
                Some(other) => {
                    return Err(encode_agent_error(&AgentError::InvalidConfig(format!(
                        "unsupported rateLimitPolicy \"{other}\""
                    ))));
                }
            }
        };

        let mut opts = AgentRunnerOptions::new(adapters, Arc::new(sandbox.clone_inner()));
        opts.default_adapter = wire.default_adapter;
        opts.rate_limit_policy = rate_limit_policy;
        opts.invocation_delay_ms = wire.invocation_delay_ms;
        if let Some(sink) = log_sink {
            opts.log_sink = Some(sink.clone_arc());
        }
        if let Some(est) = cost_estimator {
            opts.cost_estimator = Some(est.clone_arc());
        }

        let runner = AgentRunner::new(opts).map_err(|e| encode_agent_error(&e))?;
        Ok(Self {
            inner: Arc::new(runner),
        })
    }

    /// Sorted list of registered adapter names.
    #[napi]
    pub fn list_adapters(&self) -> Vec<String> {
        self.inner.list_adapters()
    }

    /// Return the [`NativeRateLimitGate`] associated with `adapter_name` (if any).
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn rate_limit_gate(&self, adapter_name: Option<String>) -> Option<NativeRateLimitGate> {
        self.inner
            .rate_limit_gate(adapter_name.as_deref())
            .map(NativeRateLimitGate::from_arc)
    }

    /// Prepare launch metadata (command, args, loopback ports, redacted env)
    /// without spawning a subprocess. Used by TS `wrapExec` middleware.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn prepare_launch(&self, request: Value) -> napi::Result<Value> {
        let parsed = parse_agent_request(request).map_err(|e| encode_agent_error(&e))?;
        let launch = self
            .inner
            .prepare_launch(&parsed)
            .await
            .map_err(|e| encode_agent_error(&e))?;
        to_json_value(&PreparedLaunchSummary::from(launch))
    }

    /// Launch `request` and return a pull-based [`NativeAgentStream`].
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn stream(
        &self,
        request: Value,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<NativeAgentStream> {
        let parsed = parse_agent_request(request).map_err(|e| encode_agent_error(&e))?;
        let cancel_handle = cancel_token.map(|tok| {
            let (handle, _rx) = AgentCancelHandle::new();
            tok.attach_agent_handle(handle.clone());
            handle
        });
        let stream = napi::bindgen_prelude::within_runtime_if_available(|| {
            self.inner.stream(parsed, cancel_handle)
        })
        .map_err(|e| encode_agent_error(&e))?;
        let cancel_handle = stream.cancel_handle();
        Ok(NativeAgentStream {
            inner: Arc::new(AsyncMutex::new(Some(stream))),
            cancel_handle,
        })
    }

    /// Execute `request` to completion without live event streaming.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn run(
        &self,
        request: Value,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<Value> {
        let parsed = parse_agent_request(request).map_err(|e| encode_agent_error(&e))?;
        let cancel_handle = cancel_token.map(|tok| {
            let (handle, _rx) = AgentCancelHandle::new();
            tok.attach_agent_handle(handle.clone());
            handle
        });
        let response = self
            .inner
            .run::<fn(AgentEvent)>(parsed, cancel_handle, None)
            .await
            .map_err(|e| encode_agent_error(&e))?;
        to_json_value(&response)
    }
}

// ============================================================================
// Standalone agent helpers
// ============================================================================

/// Prepare launch metadata for a standalone adapter specification without spawning.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub async fn prepare_agent_launch(
    adapter_spec: Value,
    request: Value,
    confined: bool,
) -> napi::Result<Value> {
    let spec: WireAdapterSpec = serde_json::from_value(adapter_spec).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid adapter spec: {e}"
        )))
    })?;
    let (_name, adapter) = build_adapter_from_spec(spec).map_err(|e| encode_agent_error(&e))?;
    let parsed_req = parse_agent_request(request).map_err(|e| encode_agent_error(&e))?;
    let launch = adapter
        .prepare_launch(&parsed_req, confined)
        .await
        .map_err(|e| encode_agent_error(&e))?;
    to_json_value(&PreparedLaunchSummary::from(launch))
}

/// Parse one Claude `stream-json` line into zero or more normalized `AgentEvent` objects.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn parse_claude_stream_json_line(
    line: String,
    fallback_model: Option<String>,
) -> napi::Result<Vec<Value>> {
    let mut parser = ClaudeStreamParser::new(fallback_model, false);
    let events = parser.parse_line(&line);
    events.iter().map(to_json_value).collect()
}

/// Parse a standalone Claude `--output-format json` envelope.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn parse_claude_json_envelope(
    stdout: String,
    fallback_model: Option<String>,
) -> napi::Result<Option<Value>> {
    match rust_parse_claude_json_envelope(&stdout, fallback_model.as_deref()) {
        Some(env) => Ok(Some(to_json_value(&env)?)),
        None => Ok(None),
    }
}

/// Classify stderr / structured details into `{ kind, retryAfterMs? }`.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn classify_agent_error(
    stderr: String,
    details: Option<Value>,
    extra_text: Option<String>,
) -> napi::Result<Value> {
    let parsed_details: Vec<TransientFailureDetail> = match details {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid transient error details: {e}"
            )))
        })?,
    };
    let classified = classify_error_kind(
        &stderr,
        &parsed_details,
        extra_text.as_deref().unwrap_or(""),
    );
    to_json_value(&classified)
}

/// Parse a `Retry-After` or natural-language backoff duration hint into milliseconds.
#[napi]
#[allow(
    clippy::needless_pass_by_value,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss
)]
pub fn parse_retry_after_ms(text: String, now_ms: Option<f64>) -> Option<f64> {
    let parsed = match now_ms {
        Some(now) if now.is_finite() => parse_retry_after_ms_with_now(&text, now.round() as i64),
        _ => rust_parse_retry_after_ms(&text),
    };
    parsed.map(|ms| ms as f64)
}

/// Extract unique loopback TCP ports from a map of `McpServerSpec` objects.
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn extract_mcp_loopback_ports_native(mcp_servers: Value) -> napi::Result<Vec<u32>> {
    let map: BTreeMap<String, McpServerSpec> =
        serde_json::from_value(mcp_servers).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid mcpServers payload: {e}"
            )))
        })?;
    Ok(extract_mcp_loopback_ports(&map)
        .into_iter()
        .map(u32::from)
        .collect())
}

/// Format one normalized `AgentEvent` into a human-readable log line (or `null`).
#[napi]
#[allow(clippy::needless_pass_by_value)]
pub fn format_agent_event_native(event: Value) -> napi::Result<Option<String>> {
    let parsed: AgentEvent = serde_json::from_value(event).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid AgentEvent payload: {e}"
        )))
    })?;
    Ok(format_agent_event(&parsed))
}

/// Return CADRE's canonical default model pricing table (USD per 1k tokens).
#[napi]
pub fn default_model_pricing_native() -> napi::Result<Value> {
    to_json_value(&default_model_pricing())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::decode_structured_error;

    #[test]
    fn agent_error_payload_preserves_codes_and_retry_meta() {
        let rl = AgentError::rate_limited("429", Some(3_000));
        let encoded =
            crate::error::format_structured_error(&crate::error::agent_error_payload(&rl));
        let decoded = decode_structured_error(&encoded).unwrap();
        assert_eq!(decoded.domain, "agent");
        assert_eq!(decoded.code, "AGENT_RATE_LIMITED");
        assert_eq!(decoded.meta.unwrap()["retryAfterMs"], 3_000);

        let sb = AgentError::from(cadre_sandbox::SandboxError::Timeout("total".into()));
        let sb_decoded = decode_structured_error(&crate::error::format_structured_error(
            &crate::error::agent_error_payload(&sb),
        ))
        .unwrap();
        assert_eq!(sb_decoded.domain, "sandbox");
        assert_eq!(sb_decoded.code, "SANDBOX_TIMEOUT");
    }

    #[test]
    fn wire_request_and_adapter_spec_parsing_works() {
        let req = parse_agent_request(serde_json::json!({
            "prompt": "hello",
            "cwd": "/tmp/work",
            "timeout": { "totalMs": 30000, "progressMs": 5000 }
        }))
        .unwrap();
        assert_eq!(req.prompt, "hello");
        assert_eq!(req.timeout.unwrap().total, Some(Duration::from_secs(30)));

        let (name, adapter) = build_adapter_from_spec(WireAdapterSpec {
            name: Some("custom-acp".into()),
            kind: "acp".into(),
            options: serde_json::json!({ "command": "my-agent", "args": ["--acp"] }),
        })
        .unwrap();
        assert_eq!(name, "custom-acp");
        assert_eq!(adapter.name(), "custom-acp");

        let bad = build_adapter_from_spec(WireAdapterSpec {
            name: None,
            kind: "unknown-backend".into(),
            options: serde_json::json!({}),
        })
        .unwrap_err();
        assert_eq!(bad.code(), "AGENT_INVALID_CONFIG");
    }

    #[test]
    fn prepared_launch_summary_omits_scratch_files_and_redacts_sensitive_env() {
        let mut env = BTreeMap::new();
        env.insert("COPILOT_GITHUB_TOKEN".into(), Some("gho_raw_secret".into()));
        env.insert("DEEPSEEK_API_KEY".into(), Some("sk-secret".into()));
        env.insert("MY_SECRET_VALUE".into(), Some("top-secret".into()));
        env.insert("AUTH_BEARER".into(), Some("bearer-123".into()));
        env.insert("DB_PASSWORD".into(), Some("hunter2".into()));
        env.insert("CUSTOM_KEY_ID".into(), Some("key-val".into()));
        env.insert("UNSET_TOKEN".into(), None);
        env.insert("RUST_LOG".into(), Some("info".into()));

        let launch = PreparedLaunch {
            adapter: "antigravity".into(),
            command: "agy".into(),
            args: vec!["acp".into(), "--stdio".into()],
            cwd: PathBuf::from("/tmp/work"),
            allowed_loopback_ports: vec![4321],
            allow_local_loopback: true,
            env,
            writable_roots: Some(vec![PathBuf::from("/tmp/work")]),
            readable_roots: vec![PathBuf::from("/tmp/read")],
            scratch_files: vec![cadre_sandbox::ScratchFile::new(
                ".config/agy/token.json",
                r#"{"access_token":"raw-oauth-token"}"#,
            )],
            timeout: None,
        };

        let json = serde_json::to_value(PreparedLaunchSummary::from(launch)).unwrap();
        assert!(json.get("scratchFiles").is_none());
        assert!(json.get("scratch_files").is_none());
        assert_eq!(json["env"]["COPILOT_GITHUB_TOKEN"], REDACTED_ENV_VALUE);
        assert_eq!(json["env"]["DEEPSEEK_API_KEY"], REDACTED_ENV_VALUE);
        assert_eq!(json["env"]["MY_SECRET_VALUE"], REDACTED_ENV_VALUE);
        assert_eq!(json["env"]["AUTH_BEARER"], REDACTED_ENV_VALUE);
        assert_eq!(json["env"]["DB_PASSWORD"], REDACTED_ENV_VALUE);
        assert_eq!(json["env"]["CUSTOM_KEY_ID"], REDACTED_ENV_VALUE);
        assert!(json["env"]["UNSET_TOKEN"].is_null());
        assert_eq!(json["env"]["RUST_LOG"], "info");
    }
}
