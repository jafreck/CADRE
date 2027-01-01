//! `PyO3` bindings for `cadre-agent`.
//!
//! Exposes `PyAgentRunner`, pull-based `PyAgentStream` (`next_event` + `cancel` +
//! `result`), `PyRateLimitGate`, `PyCostEstimator`, `PyFileAgentLogSink`,
//! `prepare_agent_launch`, and pure parsing/classification helpers with GIL
//! release on all async/blocking operations and zero Rust->Python callbacks.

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
use pyo3::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::cancel::PyCancelToken;
use crate::error::encode_agent_error;
use crate::json::{json_to_py, py_to_json};
use crate::runtime;
use crate::sandbox::{PySandbox, WireTimeoutPolicy};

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

fn parse_agent_request_py(obj: &Bound<'_, PyAny>) -> Result<AgentRequest, AgentError> {
    let mut raw = py_to_json(obj)
        .map_err(|e| AgentError::InvalidConfig(format!("invalid AgentRequest payload: {e}")))?;
    let timeout_override = if let Some(map) = raw.as_object_mut() {
        map.remove("timeout")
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

/// Redacted summary view of [`PreparedLaunch`] returned by `prepare_launch`.
/// Omits `scratch_files` and redacts sensitive environment values so logging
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

fn to_py_agent<T: Serialize>(py: Python<'_>, val: &T) -> PyResult<Py<PyAny>> {
    let json = serde_json::to_value(val).map_err(|e| {
        encode_agent_error(&AgentError::ProtocolError(format!(
            "failed to serialize agent payload: {e}"
        )))
    })?;
    Ok(json_to_py(py, &json)?.unbind())
}

// ============================================================================
// PyRateLimitGate
// ============================================================================

/// Shared or per-adapter backoff pause coordinator backed by Rust `cadre-agent`.
#[pyclass(name = "PyRateLimitGate", frozen)]
#[derive(Debug, Clone)]
pub struct PyRateLimitGate {
    inner: Arc<RateLimitGate>,
}

impl PyRateLimitGate {
    pub(crate) fn from_arc(inner: Arc<RateLimitGate>) -> Self {
        Self { inner }
    }

    pub(crate) fn clone_arc(&self) -> Arc<RateLimitGate> {
        Arc::clone(&self.inner)
    }
}

#[pymethods]
impl PyRateLimitGate {
    /// Construct a new [`PyRateLimitGate`] with optional options dict.
    #[new]
    #[pyo3(signature = (options=None))]
    pub fn new(options: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let rust_opts = match options {
            None => RateLimitGateOptions::default(),
            Some(o) if o.is_none() => RateLimitGateOptions::default(),
            Some(o) => {
                let val = py_to_json(o).map_err(|e| {
                    encode_agent_error(&AgentError::InvalidConfig(format!(
                        "invalid RateLimitGateOptions: {e}"
                    )))
                })?;
                serde_json::from_value(val).map_err(|e| {
                    encode_agent_error(&AgentError::InvalidConfig(format!(
                        "invalid RateLimitGateOptions: {e}"
                    )))
                })?
            }
        };
        let gate = RateLimitGate::new(rust_opts).map_err(|e| encode_agent_error(&e))?;
        Ok(Self {
            inner: Arc::new(gate),
        })
    }

    /// Wait until any active pause expires, returning total milliseconds waited (releases the GIL).
    #[pyo3(signature = (cancel_token=None))]
    pub fn wait_if_paused(
        &self,
        py: Python<'_>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<u64> {
        let cancel_rx = cancel_token.map(|tok| {
            let (handle, rx) = AgentCancelHandle::new();
            tok.attach_agent_handle(handle);
            rx
        });
        let inner = Arc::clone(&self.inner);
        runtime::block_on(py, async move { inner.wait_if_paused(cancel_rx).await })
            .map_err(|e| encode_agent_error(&e))
    }

    /// Record a rate-limit failure (`429`) and return the applied delay in milliseconds.
    #[pyo3(signature = (retry_after_ms=None))]
    pub fn record_rate_limit(&self, retry_after_ms: Option<f64>) -> PyResult<u64> {
        let hint = match retry_after_ms {
            Some(ms) if ms.is_finite() && ms > 0.0 => {
                Some(parse_non_neg_u64(ms, "retryAfterMs").map_err(|e| encode_agent_error(&e))?)
            }
            _ => None,
        };
        Ok(self.inner.record_rate_limit(hint))
    }

    /// Record a transport failure (`502`/`503`/`504`) and return the applied delay in milliseconds.
    #[pyo3(signature = (retry_after_ms=None))]
    pub fn record_transport_failure(&self, retry_after_ms: Option<f64>) -> PyResult<u64> {
        let hint = match retry_after_ms {
            Some(ms) if ms.is_finite() && ms > 0.0 => {
                Some(parse_non_neg_u64(ms, "retryAfterMs").map_err(|e| encode_agent_error(&e))?)
            }
            _ => None,
        };
        Ok(self.inner.record_transport_failure(hint))
    }

    /// Reset consecutive failure counters after a successful invocation.
    pub fn record_success(&self) {
        self.inner.record_success();
    }

    /// Whether the gate is currently paused.
    pub fn is_paused(&self) -> bool {
        self.inner.is_paused()
    }

    /// Remaining pause duration in milliseconds.
    pub fn remaining_pause_ms(&self) -> u64 {
        self.inner.remaining_pause_ms()
    }

    /// Snapshot of current gate state.
    pub fn state(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py_agent(py, &self.inner.state())
    }

    /// Clear any active pause and reset all failure counters.
    pub fn reset(&self) {
        self.inner.reset();
    }
}

// ============================================================================
// PyCostEstimator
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
#[pyclass(name = "PyCostEstimator", frozen)]
#[derive(Debug, Clone)]
pub struct PyCostEstimator {
    inner: Arc<CostEstimator>,
}

impl PyCostEstimator {
    pub(crate) fn clone_arc(&self) -> Arc<CostEstimator> {
        Arc::clone(&self.inner)
    }
}

#[pymethods]
impl PyCostEstimator {
    /// Construct a new [`PyCostEstimator`] with optional config dict.
    #[new]
    #[pyo3(signature = (config=None))]
    pub fn new(config: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let rust_cfg = match config {
            None => CostEstimatorConfig::default(),
            Some(o) if o.is_none() => CostEstimatorConfig::default(),
            Some(o) => {
                let val = py_to_json(o).map_err(|e| {
                    encode_agent_error(&AgentError::InvalidConfig(format!(
                        "invalid CostEstimatorConfig: {e}"
                    )))
                })?;
                let wire: WireCostConfig = serde_json::from_value(val).map_err(|e| {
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
    #[pyo3(signature = (input_tokens, output_tokens, model=None, cached_input_tokens=0, cache_write_tokens=0))]
    pub fn estimate(
        &self,
        py: Python<'_>,
        input_tokens: u64,
        output_tokens: u64,
        model: Option<&str>,
        cached_input_tokens: u64,
        cache_write_tokens: u64,
    ) -> PyResult<Py<PyAny>> {
        let est = self.inner.estimate(
            input_tokens,
            output_tokens,
            model,
            cached_input_tokens,
            cache_write_tokens,
        );
        to_py_agent(py, &est)
    }

    /// Estimate USD cost from a normalized `TokenUsage` dict.
    pub fn estimate_usage(&self, py: Python<'_>, usage: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let val = py_to_json(usage).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid TokenUsage payload: {e}"
            )))
        })?;
        let parsed: TokenUsage = serde_json::from_value(val).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid TokenUsage payload: {e}"
            )))
        })?;
        to_py_agent(py, &self.inner.estimate_usage(&parsed))
    }

    /// Format a USD value with 4 decimal places (`$0.0123`).
    #[staticmethod]
    pub fn format_usd(cost: f64) -> String {
        CostEstimator::format_usd(cost)
    }
}

// ============================================================================
// PyFileAgentLogSink & PyFileAgentLogHandle
// ============================================================================

/// Active per-invocation log handle produced by [`PyFileAgentLogSink::start`].
#[pyclass(name = "PyFileAgentLogHandle", frozen)]
#[derive(Debug)]
pub struct PyFileAgentLogHandle {
    inner: Arc<FileAgentLogHandle>,
}

#[pymethods]
impl PyFileAgentLogHandle {
    /// Record one normalized `AgentEvent` dict (releases the GIL).
    pub fn on_event(&self, py: Python<'_>, event: &Bound<'_, PyAny>) -> PyResult<()> {
        let val = py_to_json(event).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid AgentEvent payload: {e}"
            )))
        })?;
        let parsed: AgentEvent = serde_json::from_value(val).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid AgentEvent payload: {e}"
            )))
        })?;
        let inner = Arc::clone(&self.inner);
        runtime::block_on(py, async move {
            cadre_agent::AgentLogHandle::on_event(inner.as_ref(), &parsed).await;
        });
        Ok(())
    }

    /// Flush buffered log and JSONL writes to disk (releases the GIL).
    pub fn flush(&self, py: Python<'_>) {
        let inner = Arc::clone(&self.inner);
        runtime::block_on(py, async move {
            inner.flush_buffers().await;
        });
    }

    /// Finalize metadata, flush buffers, and close underlying file handles (releases the GIL).
    #[pyo3(signature = (response=None, error=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn close(
        &self,
        py: Python<'_>,
        response: Option<&Bound<'_, PyAny>>,
        error: Option<String>,
    ) -> PyResult<()> {
        let parsed_resp: Option<AgentResponse> = match response {
            None => None,
            Some(v) if v.is_none() => None,
            Some(v) => {
                let val = py_to_json(v).map_err(|e| {
                    encode_agent_error(&AgentError::InvalidConfig(format!(
                        "invalid AgentResponse payload: {e}"
                    )))
                })?;
                Some(serde_json::from_value(val).map_err(|e| {
                    encode_agent_error(&AgentError::InvalidConfig(format!(
                        "invalid AgentResponse payload: {e}"
                    )))
                })?)
            }
        };
        let inner = Arc::clone(&self.inner);
        runtime::block_on(py, async move {
            inner.finish(parsed_resp.as_ref(), error.as_deref()).await;
        });
        Ok(())
    }
}

/// Async buffered JSONL & formatted-text file log sink backed by Rust `cadre-agent`.
#[pyclass(name = "PyFileAgentLogSink", frozen)]
#[derive(Debug, Clone)]
pub struct PyFileAgentLogSink {
    inner: Arc<FileAgentLogSink>,
}

impl PyFileAgentLogSink {
    pub(crate) fn clone_arc(&self) -> Arc<FileAgentLogSink> {
        Arc::clone(&self.inner)
    }
}

#[pymethods]
impl PyFileAgentLogSink {
    /// Create a new [`PyFileAgentLogSink`] targeting `log_dir`.
    #[new]
    pub fn new(log_dir: &str) -> Self {
        Self {
            inner: Arc::new(FileAgentLogSink::new(PathBuf::from(log_dir))),
        }
    }

    /// Directory where log files are written.
    #[getter]
    pub fn log_dir(&self) -> String {
        self.inner.log_dir().to_string_lossy().into_owned()
    }

    /// Start logging for one invocation and return a [`PyFileAgentLogHandle`].
    #[pyo3(signature = (invocation_id, adapter, model=None, tags=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn start(
        &self,
        py: Python<'_>,
        invocation_id: String,
        adapter: String,
        model: Option<String>,
        tags: Option<HashMap<String, String>>,
    ) -> PyFileAgentLogHandle {
        let parsed_tags: BTreeMap<String, String> = tags.unwrap_or_default().into_iter().collect();
        let inner = Arc::clone(&self.inner);
        let handle = runtime::block_on(py, async move {
            inner
                .start_handle(&invocation_id, &adapter, model.as_deref(), parsed_tags)
                .await
        });
        PyFileAgentLogHandle {
            inner: Arc::new(handle),
        }
    }
}

// ============================================================================
// PyAgentStream & PyAgentRunner
// ============================================================================

/// Pull-based streaming handle returned by [`PyAgentRunner::stream`].
///
/// Releases the GIL on every `next_event()` and `result()` call so Python
/// `async for event in runner.stream(req):` runs with zero GIL callbacks.
#[pyclass(name = "PyAgentStream", frozen)]
#[derive(Debug)]
pub struct PyAgentStream {
    inner: Arc<AsyncMutex<Option<AgentEventStream>>>,
    cancel_handle: AgentCancelHandle,
}

impl Drop for PyAgentStream {
    fn drop(&mut self) {
        if let Ok(guard) = self.inner.try_lock()
            && guard.is_some()
        {
            self.cancel_handle
                .cancel(Some("agent stream handle dropped".to_owned()));
        }
    }
}

#[pymethods]
impl PyAgentStream {
    /// Pull the next live `AgentEvent` dict, or `None` when the stream ends (releases the GIL).
    pub fn next_event(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        let slot = Arc::clone(&self.inner);
        let maybe_ev = runtime::block_on(py, async move {
            let mut guard = slot.lock().await;
            let stream = guard.as_mut()?;
            stream.next_event().await
        });
        match maybe_ev {
            Some(ev) => Ok(Some(to_py_agent(py, &ev)?)),
            None => Ok(None),
        }
    }

    /// Trigger cooperative cancellation (sends ACP `session/cancel` before SIGTERM).
    #[pyo3(signature = (reason=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn cancel(&self, reason: Option<String>) {
        self.cancel_handle.cancel(reason);
    }

    /// Wait for the final `AgentResponse` dict (releases the GIL).
    pub fn result(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let slot = Arc::clone(&self.inner);
        let response = runtime::block_on(py, async move {
            let stream = {
                let mut guard = slot.lock().await;
                guard.take().ok_or_else(|| {
                    AgentError::ProtocolError("PyAgentStream result already consumed".to_owned())
                })?
            };
            stream.finish().await
        })
        .map_err(|e| encode_agent_error(&e))?;
        to_py_agent(py, &response)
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
#[pyclass(name = "PyAgentRunner", frozen)]
#[derive(Debug)]
pub struct PyAgentRunner {
    inner: Arc<AgentRunner>,
}

#[pymethods]
impl PyAgentRunner {
    /// Construct a new [`PyAgentRunner`] attached to an immutable [`PySandbox`].
    #[new]
    #[pyo3(signature = (config, sandbox, shared_gate=None, log_sink=None, cost_estimator=None, explicit_gates=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        config: &Bound<'_, PyAny>,
        sandbox: &PySandbox,
        shared_gate: Option<&PyRateLimitGate>,
        log_sink: Option<&PyFileAgentLogSink>,
        cost_estimator: Option<&PyCostEstimator>,
        explicit_gates: Option<HashMap<String, PyRef<'_, PyRateLimitGate>>>,
    ) -> PyResult<Self> {
        let val = py_to_json(config).map_err(|e| {
            encode_agent_error(&AgentError::InvalidConfig(format!(
                "invalid AgentRunner config: {e}"
            )))
        })?;
        let wire: WireRunnerConfig = serde_json::from_value(val).map_err(|e| {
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
    pub fn list_adapters(&self) -> Vec<String> {
        self.inner.list_adapters()
    }

    /// Return the [`PyRateLimitGate`] associated with `adapter_name` (if any).
    #[pyo3(signature = (adapter_name=None))]
    pub fn rate_limit_gate(&self, adapter_name: Option<&str>) -> Option<PyRateLimitGate> {
        self.inner
            .rate_limit_gate(adapter_name)
            .map(PyRateLimitGate::from_arc)
    }

    /// Prepare redacted launch metadata without spawning a subprocess (releases the GIL).
    pub fn prepare_launch(
        &self,
        py: Python<'_>,
        request: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let parsed = parse_agent_request_py(request).map_err(|e| encode_agent_error(&e))?;
        let inner = Arc::clone(&self.inner);
        let launch = runtime::block_on(py, async move { inner.prepare_launch(&parsed).await })
            .map_err(|e| encode_agent_error(&e))?;
        to_py_agent(py, &PreparedLaunchSummary::from(launch))
    }

    /// Launch `request` and return a pull-based [`PyAgentStream`].
    #[pyo3(signature = (request, cancel_token=None))]
    pub fn stream(
        &self,
        request: &Bound<'_, PyAny>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<PyAgentStream> {
        let parsed = parse_agent_request_py(request).map_err(|e| encode_agent_error(&e))?;
        let cancel_handle = cancel_token.map(|tok| {
            let (handle, _rx) = AgentCancelHandle::new();
            tok.attach_agent_handle(handle.clone());
            handle
        });
        let _guard = runtime::enter();
        let stream = self
            .inner
            .stream(parsed, cancel_handle)
            .map_err(|e| encode_agent_error(&e))?;
        let cancel_handle = stream.cancel_handle();
        Ok(PyAgentStream {
            inner: Arc::new(AsyncMutex::new(Some(stream))),
            cancel_handle,
        })
    }

    /// Execute `request` to completion without live event streaming (releases the GIL).
    #[pyo3(signature = (request, cancel_token=None))]
    pub fn run(
        &self,
        py: Python<'_>,
        request: &Bound<'_, PyAny>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<Py<PyAny>> {
        let parsed = parse_agent_request_py(request).map_err(|e| encode_agent_error(&e))?;
        let cancel_handle = cancel_token.map(|tok| {
            let (handle, _rx) = AgentCancelHandle::new();
            tok.attach_agent_handle(handle.clone());
            handle
        });
        let inner = Arc::clone(&self.inner);
        let response = runtime::block_on(py, async move {
            inner
                .run::<fn(AgentEvent)>(parsed, cancel_handle, None)
                .await
        })
        .map_err(|e| encode_agent_error(&e))?;
        to_py_agent(py, &response)
    }
}

// ============================================================================
// Standalone agent helpers
// ============================================================================

/// Prepare redacted launch metadata for a standalone adapter spec without spawning.
#[pyfunction]
pub fn prepare_agent_launch(
    py: Python<'_>,
    adapter_spec: &Bound<'_, PyAny>,
    request: &Bound<'_, PyAny>,
    confined: bool,
) -> PyResult<Py<PyAny>> {
    let val = py_to_json(adapter_spec).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid adapter spec: {e}"
        )))
    })?;
    let spec: WireAdapterSpec = serde_json::from_value(val).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid adapter spec: {e}"
        )))
    })?;
    let (_name, adapter) = build_adapter_from_spec(spec).map_err(|e| encode_agent_error(&e))?;
    let parsed_req = parse_agent_request_py(request).map_err(|e| encode_agent_error(&e))?;
    let launch = runtime::block_on(py, async move {
        adapter.prepare_launch(&parsed_req, confined).await
    })
    .map_err(|e| encode_agent_error(&e))?;
    to_py_agent(py, &PreparedLaunchSummary::from(launch))
}

/// Parse one Claude `stream-json` line into zero or more normalized `AgentEvent` dicts.
#[pyfunction]
#[pyo3(signature = (line, fallback_model=None))]
#[allow(clippy::needless_pass_by_value)]
pub fn parse_claude_stream_json_line(
    py: Python<'_>,
    line: &str,
    fallback_model: Option<String>,
) -> PyResult<Vec<Py<PyAny>>> {
    let mut parser = ClaudeStreamParser::new(fallback_model, false);
    let events = parser.parse_line(line);
    events.iter().map(|ev| to_py_agent(py, ev)).collect()
}

/// Parse a standalone Claude `--output-format json` envelope.
#[pyfunction]
#[pyo3(signature = (stdout, fallback_model=None))]
pub fn parse_claude_json_envelope(
    py: Python<'_>,
    stdout: &str,
    fallback_model: Option<&str>,
) -> PyResult<Option<Py<PyAny>>> {
    match rust_parse_claude_json_envelope(stdout, fallback_model) {
        Some(env) => Ok(Some(to_py_agent(py, &env)?)),
        None => Ok(None),
    }
}

/// Classify stderr / structured details into `{"kind": ..., "retryAfterMs"?: ...}`.
#[pyfunction]
#[pyo3(signature = (stderr, details=None, extra_text=None))]
pub fn classify_agent_error(
    py: Python<'_>,
    stderr: &str,
    details: Option<&Bound<'_, PyAny>>,
    extra_text: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let parsed_details: Vec<TransientFailureDetail> = match details {
        None => Vec::new(),
        Some(v) if v.is_none() => Vec::new(),
        Some(v) => {
            let val = py_to_json(v).map_err(|e| {
                encode_agent_error(&AgentError::InvalidConfig(format!(
                    "invalid transient error details: {e}"
                )))
            })?;
            serde_json::from_value(val).map_err(|e| {
                encode_agent_error(&AgentError::InvalidConfig(format!(
                    "invalid transient error details: {e}"
                )))
            })?
        }
    };
    let classified = classify_error_kind(stderr, &parsed_details, extra_text.unwrap_or(""));
    to_py_agent(py, &classified)
}

/// Parse a `Retry-After` or natural-language backoff duration hint into milliseconds.
#[pyfunction]
#[pyo3(signature = (text, now_ms=None))]
#[allow(clippy::cast_possible_truncation)]
pub fn parse_retry_after_ms(text: &str, now_ms: Option<f64>) -> Option<u64> {
    match now_ms {
        Some(now) if now.is_finite() => parse_retry_after_ms_with_now(text, now.round() as i64),
        _ => rust_parse_retry_after_ms(text),
    }
}

/// Extract unique loopback TCP ports from a dict of `McpServerSpec` objects.
#[pyfunction]
pub fn extract_mcp_loopback_ports_py(mcp_servers: &Bound<'_, PyAny>) -> PyResult<Vec<u16>> {
    let val = py_to_json(mcp_servers).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid mcpServers payload: {e}"
        )))
    })?;
    let map: BTreeMap<String, McpServerSpec> = serde_json::from_value(val).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid mcpServers payload: {e}"
        )))
    })?;
    Ok(extract_mcp_loopback_ports(&map))
}

/// Format one normalized `AgentEvent` dict into a human-readable log line (or `None`).
#[pyfunction]
pub fn format_agent_event_py(event: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    let val = py_to_json(event).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid AgentEvent payload: {e}"
        )))
    })?;
    let parsed: AgentEvent = serde_json::from_value(val).map_err(|e| {
        encode_agent_error(&AgentError::InvalidConfig(format!(
            "invalid AgentEvent payload: {e}"
        )))
    })?;
    Ok(format_agent_event(&parsed))
}

/// Return CADRE's canonical default model pricing table (USD per 1k tokens).
#[pyfunction]
pub fn default_model_pricing_py(py: Python<'_>) -> PyResult<Py<PyAny>> {
    to_py_agent(py, &default_model_pricing())
}

/// Register agent classes and functions on the `_native` module.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyRateLimitGate>()?;
    m.add_class::<PyCostEstimator>()?;
    m.add_class::<PyFileAgentLogSink>()?;
    m.add_class::<PyFileAgentLogHandle>()?;
    m.add_class::<PyAgentStream>()?;
    m.add_class::<PyAgentRunner>()?;
    m.add_function(wrap_pyfunction!(prepare_agent_launch, m)?)?;
    m.add_function(wrap_pyfunction!(parse_claude_stream_json_line, m)?)?;
    m.add_function(wrap_pyfunction!(parse_claude_json_envelope, m)?)?;
    m.add_function(wrap_pyfunction!(classify_agent_error, m)?)?;
    m.add_function(wrap_pyfunction!(parse_retry_after_ms, m)?)?;
    m.add_function(wrap_pyfunction!(extract_mcp_loopback_ports_py, m)?)?;
    m.add_function(wrap_pyfunction!(format_agent_event_py, m)?)?;
    m.add_function(wrap_pyfunction!(default_model_pricing_py, m)?)?;
    Ok(())
}
