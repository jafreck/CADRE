//! Shared or per-adapter backoff pause coordinator for rate limits and transport storms.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::error::AgentError;
use crate::types::BoxAgentFuture;

/// Pluggable monotonic/epoch clock returning milliseconds.
pub trait RateLimitClock: Send + Sync + fmt::Debug {
    /// Current timestamp in milliseconds.
    fn now_ms(&self) -> u64;
}

/// Default wall-clock implementation backed by [`SystemTime`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl RateLimitClock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

/// Pluggable async sleeper supporting cooperative cancellation.
pub trait RateLimitSleeper: Send + Sync + fmt::Debug {
    /// Sleep for `duration_ms` milliseconds unless `cancel_rx` fires first.
    fn sleep(
        &self,
        duration_ms: u64,
        cancel_rx: Option<watch::Receiver<Option<String>>>,
    ) -> BoxAgentFuture<'_, Result<(), AgentError>>;
}

/// Default async sleeper backed by [`tokio::time::sleep`].
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioSleeper;

impl RateLimitSleeper for TokioSleeper {
    fn sleep(
        &self,
        duration_ms: u64,
        cancel_rx: Option<watch::Receiver<Option<String>>>,
    ) -> BoxAgentFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let sleep_fut = tokio::time::sleep(Duration::from_millis(duration_ms));
            tokio::pin!(sleep_fut);
            if let Some(mut rx) = cancel_rx {
                if let Some(reason) = rx.borrow().clone() {
                    return Err(AgentError::Cancelled(reason));
                }
                loop {
                    tokio::select! {
                        biased;
                        changed = rx.changed() => {
                            if changed.is_ok() {
                                if let Some(reason) = rx.borrow().clone() {
                                    return Err(AgentError::Cancelled(reason));
                                }
                            } else {
                                // Cancel sender was dropped; finish sleeping instead of busy-spinning.
                                sleep_fut.await;
                                return Ok(());
                            }
                        }
                        () = &mut sleep_fut => return Ok(()),
                    }
                }
            }
            sleep_fut.await;
            Ok(())
        })
    }
}

/// Configuration for [`RateLimitGate`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitGateOptions {
    /// Initial backoff delay in milliseconds (default: `5_000`).
    #[serde(default = "default_base_delay_ms")]
    pub base_delay_ms: u64,
    /// Upper bound on pause duration in milliseconds (default: `120_000`).
    #[serde(default = "default_max_delay_ms")]
    pub max_delay_ms: u64,
    /// Exponential backoff multiplier (`>= 1.0`, default: `2.0`).
    #[serde(default = "default_backoff_multiplier")]
    pub backoff_multiplier: f64,
    /// Consecutive transport failures required before pausing without an explicit hint (default: `3`).
    #[serde(default = "default_transport_storm_threshold")]
    pub transport_storm_threshold: u32,
}

const fn default_base_delay_ms() -> u64 {
    5_000
}

const fn default_max_delay_ms() -> u64 {
    120_000
}

const fn default_backoff_multiplier() -> f64 {
    2.0
}

const fn default_transport_storm_threshold() -> u32 {
    3
}

impl Default for RateLimitGateOptions {
    fn default() -> Self {
        Self {
            base_delay_ms: default_base_delay_ms(),
            max_delay_ms: default_max_delay_ms(),
            backoff_multiplier: default_backoff_multiplier(),
            transport_storm_threshold: default_transport_storm_threshold(),
        }
    }
}

/// Snapshot of [`RateLimitGate`] state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitGateState {
    /// Whether the gate is currently pausing launches.
    pub paused: bool,
    /// Remaining pause duration in milliseconds (`0` when unpaused).
    pub remaining_pause_ms: u64,
    /// Consecutive rate-limit failures recorded since the last success.
    pub consecutive_rate_limits: u32,
    /// Consecutive transport failures recorded since the last success.
    pub consecutive_transport_failures: u32,
}

/// Coordination strategy for [`crate::runner::AgentRunner`].
#[derive(Debug, Clone, Default)]
pub enum RateLimitPolicy {
    /// Independent [`RateLimitGate`] per registered adapter (default).
    #[default]
    PerAdapter,
    /// One shared [`RateLimitGate`] across all adapters.
    Shared(Arc<RateLimitGate>),
    /// Explicit mapping of adapter names to gates.
    ExplicitMap(BTreeMap<String, Arc<RateLimitGate>>),
    /// Disable rate-limit gating.
    None,
}

#[derive(Debug, Default)]
struct GateInner {
    paused_until_ms: u64,
    consecutive_rate_limits: u32,
    consecutive_transport_failures: u32,
}

/// Shared or per-adapter backoff pause coordinator for rate limits and transport storms.
#[derive(Debug)]
pub struct RateLimitGate {
    base_delay_ms: u64,
    max_delay_ms: u64,
    backoff_multiplier: f64,
    transport_storm_threshold: u32,
    clock: Arc<dyn RateLimitClock>,
    sleeper: Arc<dyn RateLimitSleeper>,
    inner: Mutex<GateInner>,
}

impl RateLimitGate {
    /// Create a new [`RateLimitGate`] using the system clock and Tokio sleeper.
    pub fn new(options: RateLimitGateOptions) -> Result<Self, AgentError> {
        Self::with_clock_and_sleeper(options, Arc::new(SystemClock), Arc::new(TokioSleeper))
    }

    /// Create a new [`RateLimitGate`] with injectable clock and sleeper (for deterministic tests).
    pub fn with_clock_and_sleeper(
        options: RateLimitGateOptions,
        clock: Arc<dyn RateLimitClock>,
        sleeper: Arc<dyn RateLimitSleeper>,
    ) -> Result<Self, AgentError> {
        if !options.backoff_multiplier.is_finite() || options.backoff_multiplier < 1.0 {
            return Err(AgentError::InvalidConfig(format!(
                "backoffMultiplier must be a finite number >= 1 (received {})",
                options.backoff_multiplier
            )));
        }
        if options.transport_storm_threshold < 1 {
            return Err(AgentError::InvalidConfig(format!(
                "transportStormThreshold must be >= 1 (received {})",
                options.transport_storm_threshold
            )));
        }

        Ok(Self {
            base_delay_ms: options.base_delay_ms,
            max_delay_ms: options.max_delay_ms,
            backoff_multiplier: options.backoff_multiplier,
            transport_storm_threshold: options.transport_storm_threshold,
            clock,
            sleeper,
            inner: Mutex::new(GateInner::default()),
        })
    }

    /// Wait until any active pause window expires, returning total milliseconds waited.
    #[tracing::instrument(name = "agent.rate_limit.wait", skip(self, cancel_rx))]
    pub async fn wait_if_paused(
        &self,
        cancel_rx: Option<watch::Receiver<Option<String>>>,
    ) -> Result<u64, AgentError> {
        let mut total_waited: u64 = 0;
        loop {
            if let Some(ref rx) = cancel_rx
                && let Some(reason) = rx.borrow().clone()
            {
                return Err(AgentError::Cancelled(reason));
            }
            let remaining = self.remaining_pause_ms();
            if remaining == 0 {
                return Ok(total_waited);
            }
            self.sleeper.sleep(remaining, cancel_rx.clone()).await?;
            total_waited = total_waited.saturating_add(remaining);
        }
    }

    /// Record a rate-limit failure (`429`), extending the pause window and returning the applied delay.
    pub fn record_rate_limit(&self, retry_after_ms: Option<u64>) -> u64 {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.consecutive_rate_limits = inner.consecutive_rate_limits.saturating_add(1);
        let exponent = inner.consecutive_rate_limits.saturating_sub(1);
        let delay_ms = self.compute_delay(exponent, retry_after_ms);
        self.extend_pause(&mut inner, delay_ms, "rate-limit");
        delay_ms
    }

    /// Record a transport failure (`502`/`503`/`504`/network error).
    ///
    /// Returns `0` until `transport_storm_threshold` consecutive failures accumulate unless
    /// an explicit positive `retry_after_ms` hint is supplied.
    pub fn record_transport_failure(&self, retry_after_ms: Option<u64>) -> u64 {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.consecutive_transport_failures =
            inner.consecutive_transport_failures.saturating_add(1);
        let has_explicit_hint = retry_after_ms.is_some_and(|ms| ms > 0);
        if !has_explicit_hint
            && inner.consecutive_transport_failures < self.transport_storm_threshold
        {
            return 0;
        }
        let exponent = inner
            .consecutive_transport_failures
            .saturating_sub(self.transport_storm_threshold);
        let delay_ms = self.compute_delay(exponent, retry_after_ms);
        self.extend_pause(&mut inner, delay_ms, "transport");
        delay_ms
    }

    /// Reset consecutive failure counters after a successful invocation.
    pub fn record_success(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.consecutive_rate_limits = 0;
        inner.consecutive_transport_failures = 0;
    }

    /// Returns `true` if the gate is currently paused.
    pub fn is_paused(&self) -> bool {
        self.remaining_pause_ms() > 0
    }

    /// Remaining pause duration in milliseconds (`0` if not paused).
    pub fn remaining_pause_ms(&self) -> u64 {
        let now = self.clock.now_ms();
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.paused_until_ms.saturating_sub(now)
    }

    /// Snapshot of current gate state.
    pub fn state(&self) -> RateLimitGateState {
        let now = self.clock.now_ms();
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remaining_pause_ms = inner.paused_until_ms.saturating_sub(now);
        RateLimitGateState {
            paused: remaining_pause_ms > 0,
            remaining_pause_ms,
            consecutive_rate_limits: inner.consecutive_rate_limits,
            consecutive_transport_failures: inner.consecutive_transport_failures,
        }
    }

    /// Clear any active pause and reset all consecutive failure counters.
    pub fn reset(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.paused_until_ms = 0;
        inner.consecutive_rate_limits = 0;
        inner.consecutive_transport_failures = 0;
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn compute_delay(&self, exponent: u32, retry_after_ms: Option<u64>) -> u64 {
        if let Some(hint) = retry_after_ms
            && hint > 0
        {
            return hint.min(self.max_delay_ms);
        }
        let exp_i32 = i32::try_from(exponent).unwrap_or(i32::MAX);
        let backoff = (self.base_delay_ms as f64) * self.backoff_multiplier.powi(exp_i32);
        if !backoff.is_finite() || backoff >= (self.max_delay_ms as f64) {
            self.max_delay_ms
        } else if backoff <= 0.0 {
            0
        } else {
            backoff.round() as u64
        }
    }

    fn extend_pause(&self, inner: &mut GateInner, delay_ms: u64, reason: &'static str) {
        let candidate = self.clock.now_ms().saturating_add(delay_ms);
        if candidate > inner.paused_until_ms {
            inner.paused_until_ms = candidate;
        }
        tracing::warn!(
            reason,
            delay_ms,
            consecutive_rate_limits = inner.consecutive_rate_limits,
            consecutive_transport_failures = inner.consecutive_transport_failures,
            "RateLimitGate paused launches"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::types::AgentCancelHandle;

    #[derive(Debug)]
    struct MockClock {
        now: Arc<AtomicU64>,
    }

    impl RateLimitClock for MockClock {
        fn now_ms(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }
    }

    #[derive(Debug)]
    struct MockSleeper {
        now: Arc<AtomicU64>,
        sleeps: Arc<Mutex<Vec<u64>>>,
    }

    impl RateLimitSleeper for MockSleeper {
        fn sleep(
            &self,
            duration_ms: u64,
            cancel_rx: Option<watch::Receiver<Option<String>>>,
        ) -> BoxAgentFuture<'_, Result<(), AgentError>> {
            Box::pin(async move {
                if let Some(rx) = cancel_rx
                    && let Some(reason) = rx.borrow().clone()
                {
                    return Err(AgentError::Cancelled(reason));
                }
                self.sleeps.lock().unwrap().push(duration_ms);
                self.now.fetch_add(duration_ms, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    fn make_deterministic_gate(
        options: RateLimitGateOptions,
    ) -> (RateLimitGate, Arc<AtomicU64>, Arc<Mutex<Vec<u64>>>) {
        let now = Arc::new(AtomicU64::new(1_000));
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let gate = RateLimitGate::with_clock_and_sleeper(
            options,
            Arc::new(MockClock {
                now: Arc::clone(&now),
            }),
            Arc::new(MockSleeper {
                now: Arc::clone(&now),
                sleeps: Arc::clone(&sleeps),
            }),
        )
        .unwrap();
        (gate, now, sleeps)
    }

    #[test]
    fn validates_options() {
        let bad_mult = RateLimitGate::new(RateLimitGateOptions {
            backoff_multiplier: 0.5,
            ..Default::default()
        });
        assert_eq!(bad_mult.unwrap_err().code(), "AGENT_INVALID_CONFIG");

        let bad_threshold = RateLimitGate::new(RateLimitGateOptions {
            transport_storm_threshold: 0,
            ..Default::default()
        });
        assert_eq!(bad_threshold.unwrap_err().code(), "AGENT_INVALID_CONFIG");
    }

    #[tokio::test]
    async fn exponential_rate_limit_backoff_and_wait() {
        let (gate, _now, sleeps) = make_deterministic_gate(RateLimitGateOptions {
            base_delay_ms: 1_000,
            max_delay_ms: 5_000,
            backoff_multiplier: 2.0,
            transport_storm_threshold: 3,
        });

        assert_eq!(gate.record_rate_limit(None), 1_000);
        assert!(gate.is_paused());
        assert_eq!(gate.remaining_pause_ms(), 1_000);

        let waited = gate.wait_if_paused(None).await.unwrap();
        assert_eq!(waited, 1_000);
        assert!(!gate.is_paused());
        assert_eq!(*sleeps.lock().unwrap(), vec![1_000]);

        assert_eq!(gate.record_rate_limit(None), 2_000);
        assert_eq!(gate.record_rate_limit(None), 4_000);
        assert_eq!(gate.record_rate_limit(None), 5_000); // capped at max_delay_ms

        gate.record_success();
        let state = gate.state();
        assert_eq!(state.consecutive_rate_limits, 0);
        assert_eq!(state.consecutive_transport_failures, 0);

        // Explicit retry_after_ms overrides backoff (capped at max_delay_ms)
        assert_eq!(gate.record_rate_limit(Some(9_999)), 5_000);
        assert_eq!(gate.record_rate_limit(Some(750)), 750);
    }

    #[tokio::test]
    async fn transport_storm_threshold_and_cancellation() {
        let (gate, _now, _sleeps) = make_deterministic_gate(RateLimitGateOptions {
            base_delay_ms: 2_000,
            max_delay_ms: 10_000,
            backoff_multiplier: 2.0,
            transport_storm_threshold: 3,
        });

        // Below threshold without explicit hint -> no pause
        assert_eq!(gate.record_transport_failure(None), 0);
        assert_eq!(gate.record_transport_failure(None), 0);
        assert!(!gate.is_paused());

        // 3rd failure trips storm pause
        assert_eq!(gate.record_transport_failure(None), 2_000);
        assert!(gate.is_paused());

        // Pre-cancelled token aborts immediately
        let (cancel_handle, cancel_rx) = AgentCancelHandle::new();
        cancel_handle.cancel(Some("aborted by caller".into()));
        let err = gate.wait_if_paused(Some(cancel_rx)).await.unwrap_err();
        assert_eq!(err.code(), "AGENT_CANCELLED");

        gate.reset();
        assert!(!gate.is_paused());
        assert_eq!(gate.state().consecutive_transport_failures, 0);
    }

    #[tokio::test]
    async fn tokio_sleeper_waits_full_duration_when_cancel_sender_dropped() {
        let (tx, rx) = watch::channel::<Option<String>>(None);
        drop(tx);

        let started = tokio::time::Instant::now();
        TokioSleeper
            .sleep(80, Some(rx))
            .await
            .expect("sleep should complete normally after cancel sender drops");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(60),
            "TokioSleeper returned too early ({elapsed:?}); would busy-loop on dropped sender"
        );
    }
}
