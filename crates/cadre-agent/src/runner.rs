use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::acp::run_acp_session;
use crate::error::{AgentErrorKind, Result};
use crate::log_sink::FileLogSink;
use crate::rate_limit::RateLimitGate;
use crate::types::{AgentEvent, AgentResponse, AgentRunRequest};

/// Default cooldown applied when an agent returns `RateLimit` without a `retry_after_ms` hint.
const DEFAULT_RATE_LIMIT_COOLDOWN_MS: u64 = 5_000;

/// High-level generic ACP runner coordinating shared rate-limit cooldowns, optional
/// direct-to-disk JSONL event logging, and confined ACP execution.
#[derive(Debug, Clone, Default)]
pub struct AgentRunner {
    rate_limit_gate: RateLimitGate,
}

impl AgentRunner {
    /// Creates a new `AgentRunner` with a fresh `RateLimitGate`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an `AgentRunner` sharing an existing `RateLimitGate`.
    pub const fn with_rate_limit_gate(rate_limit_gate: RateLimitGate) -> Self {
        Self { rate_limit_gate }
    }

    /// Returns a reference to the runner's `RateLimitGate`.
    pub const fn rate_limit_gate(&self) -> &RateLimitGate {
        &self.rate_limit_gate
    }

    /// Executes an ACP agent run to completion without streaming events to a channel.
    pub async fn run(
        &self,
        request: AgentRunRequest,
        cancel: CancellationToken,
    ) -> Result<AgentResponse> {
        self.run_inner(request, cancel, None).await
    }

    /// Executes an ACP agent run while streaming normalized `AgentEvent`s to `events`.
    pub async fn run_streaming(
        &self,
        request: AgentRunRequest,
        cancel: CancellationToken,
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<AgentResponse> {
        self.run_inner(request, cancel, Some(events)).await
    }

    async fn run_inner(
        &self,
        request: AgentRunRequest,
        cancel: CancellationToken,
        event_tx: Option<mpsc::Sender<AgentEvent>>,
    ) -> Result<AgentResponse> {
        if let Some(key) = request.acp_launch.rate_limit_key.as_deref() {
            self.rate_limit_gate.wait_if_limited(key, &cancel).await?;
        }

        let log_sink = match request.acp_launch.log_file.as_deref() {
            Some(path) => Some(FileLogSink::open(path).await?),
            None => None,
        };

        let result = run_acp_session(&request, cancel, event_tx, log_sink.as_ref()).await;

        if let Some(sink) = log_sink {
            sink.finish().await?;
        }

        let response = result?;

        if response.error_kind == Some(AgentErrorKind::RateLimit)
            && let Some(key) = request.acp_launch.rate_limit_key.as_deref()
        {
            let cooldown_ms = response
                .retry_after_ms
                .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN_MS);
            self.rate_limit_gate
                .record_cooldown(key, Duration::from_millis(cooldown_ms));
        }

        Ok(response)
    }
}
