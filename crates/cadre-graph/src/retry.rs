//! Pure synchronous retry policy and state machine.
//!
//! Supports independent logical (`max_attempts`) and transient/infrastructure
//! (`max_infra_retries`) retry budgets, fixed/linear/exponential backoff capped
//! at `max_delay_ms`, and optional server-hinted `retry_after_ms` overrides.

use serde::{Deserialize, Serialize};

use crate::error::{GraphError, GraphResult};

/// Default base backoff delay in milliseconds.
pub const DEFAULT_BASE_DELAY_MS: u64 = 500;

/// Default maximum backoff delay in milliseconds.
pub const DEFAULT_MAX_DELAY_MS: u64 = 30_000;

/// Backoff curve used between retries when no `retry_after_ms` hint is supplied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackoffStrategy {
    /// Constant delay equal to `base_delay_ms`.
    Fixed,
    /// Linear growth: `base_delay_ms * (retry_index + 1)`.
    Linear,
    /// Exponential growth: `base_delay_ms * 2^retry_index`.
    #[default]
    Exponential,
}

const fn default_max_attempts() -> u32 {
    1
}

const fn default_base_delay_ms() -> u64 {
    DEFAULT_BASE_DELAY_MS
}

const fn default_max_delay_ms() -> u64 {
    DEFAULT_MAX_DELAY_MS
}

/// Declarative retry configuration for a task node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryPolicy {
    /// Maximum logical attempts (including the initial attempt). Must be `>= 1`.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    /// Independent retry budget for transient/infra failures (does not consume `max_attempts`).
    #[serde(default)]
    pub max_infra_retries: u32,
    /// Backoff strategy (default: `exponential`).
    #[serde(default)]
    pub backoff: BackoffStrategy,
    /// Base delay in milliseconds (default: `500`).
    #[serde(default = "default_base_delay_ms")]
    pub base_delay_ms: u64,
    /// Maximum backoff delay cap in milliseconds (default: `30_000`).
    #[serde(default = "default_max_delay_ms")]
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            max_infra_retries: 0,
            backoff: BackoffStrategy::Exponential,
            base_delay_ms: default_base_delay_ms(),
            max_delay_ms: default_max_delay_ms(),
        }
    }
}

impl RetryPolicy {
    /// Validate policy invariants (`max_attempts >= 1`).
    pub fn validate(&self) -> GraphResult<()> {
        if self.max_attempts == 0 {
            return Err(GraphError::InvalidDefinition(
                "RetryPolicy.maxAttempts must be an integer >= 1 (received 0)".into(),
            ));
        }
        Ok(())
    }

    /// Compute the backoff delay in milliseconds for zero-based `retry_index`,
    /// honoring an optional `retry_after_ms` hint capped at `max_delay_ms`.
    pub fn compute_backoff_ms(&self, retry_index: u32, retry_after_ms: Option<u64>) -> u64 {
        if let Some(hint) = retry_after_ms {
            return hint.min(self.max_delay_ms);
        }
        let raw = match self.backoff {
            BackoffStrategy::Fixed => self.base_delay_ms,
            BackoffStrategy::Linear => self
                .base_delay_ms
                .saturating_mul(u64::from(retry_index).saturating_add(1)),
            BackoffStrategy::Exponential => {
                let factor = 1u64.checked_shl(retry_index).unwrap_or(u64::MAX);
                self.base_delay_ms.saturating_mul(factor)
            }
        };
        raw.min(self.max_delay_ms)
    }
}

/// Decision returned by [`RetryState::on_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "decision",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RetryDecision {
    /// Schedule a retry after `delay_ms` milliseconds.
    RetryAfter {
        /// Backoff delay in milliseconds before the next attempt.
        delay_ms: u64,
        /// 1-based retry counter for the budget that was consumed.
        attempt: u32,
        /// `true` if this retry consumed the transient/infra budget rather than logical attempts.
        infra: bool,
    },
    /// No retry budget remains (or logical retry was vetoed); fail terminally.
    Exhausted,
}

/// Stateful per-task retry budget tracker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryState {
    policy: RetryPolicy,
    logical_attempt: u32,
    infra_retries: u32,
}

impl RetryState {
    /// Create a validated [`RetryState`] starting before attempt 1.
    pub fn new(policy: RetryPolicy) -> GraphResult<Self> {
        Self::from_counts(policy, 0, 0)
    }

    /// Create a validated [`RetryState`] initialized directly from prior completed
    /// `logical_attempt` and consumed `infra_retries` counts in O(1) time.
    pub fn from_counts(
        policy: RetryPolicy,
        logical_attempt: u32,
        infra_retries: u32,
    ) -> GraphResult<Self> {
        policy.validate()?;
        Ok(Self {
            policy,
            logical_attempt,
            infra_retries,
        })
    }

    /// Underlying retry policy.
    pub const fn policy(&self) -> &RetryPolicy {
        &self.policy
    }

    /// 1-based logical attempt number for the current/next execution.
    pub const fn current_attempt(&self) -> u32 {
        self.logical_attempt.saturating_add(1)
    }

    /// Number of transient/infra retries consumed so far.
    pub const fn infra_retries(&self) -> u32 {
        self.infra_retries
    }

    /// Record a failed attempt and determine whether to retry or exhaust.
    pub fn on_failure(
        &mut self,
        is_transient: bool,
        should_retry_logical: bool,
        retry_after_ms: Option<u64>,
    ) -> RetryDecision {
        if is_transient && self.infra_retries < self.policy.max_infra_retries {
            self.infra_retries += 1;
            let delay_ms = self
                .policy
                .compute_backoff_ms(self.infra_retries - 1, retry_after_ms);
            return RetryDecision::RetryAfter {
                delay_ms,
                attempt: self.infra_retries,
                infra: true,
            };
        }

        let completed_attempt = self.logical_attempt.saturating_add(1);
        self.logical_attempt = completed_attempt;
        if completed_attempt < self.policy.max_attempts && should_retry_logical {
            let delay_ms = self
                .policy
                .compute_backoff_ms(completed_attempt - 1, retry_after_ms);
            RetryDecision::RetryAfter {
                delay_ms,
                attempt: completed_attempt,
                infra: false,
            }
        } else {
            RetryDecision::Exhausted
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_max_attempts() {
        let err = RetryState::new(RetryPolicy {
            max_attempts: 0,
            ..RetryPolicy::default()
        })
        .unwrap_err();
        assert_eq!(err.code(), "GRAPH_INVALID_DEFINITION");
    }

    #[test]
    fn tracks_independent_infra_and_logical_budgets() {
        let mut state = RetryState::new(RetryPolicy {
            max_attempts: 2,
            max_infra_retries: 2,
            backoff: BackoffStrategy::Exponential,
            base_delay_ms: 1000,
            max_delay_ms: 10_000,
        })
        .unwrap();

        assert_eq!(state.current_attempt(), 1);
        // Transient failure 1 does NOT increment logical attempt
        assert_eq!(
            state.on_failure(true, true, None),
            RetryDecision::RetryAfter {
                delay_ms: 1000,
                attempt: 1,
                infra: true,
            }
        );
        assert_eq!(state.current_attempt(), 1);
        assert_eq!(state.infra_retries(), 1);

        // Logical failure 1 consumes logical attempt 1 -> schedules attempt 2
        assert_eq!(
            state.on_failure(false, true, None),
            RetryDecision::RetryAfter {
                delay_ms: 1000,
                attempt: 1,
                infra: false,
            }
        );
        assert_eq!(state.current_attempt(), 2);

        // Transient failure 2 still has infra budget (2 of 2) -> exponential 2000ms
        assert_eq!(
            state.on_failure(true, true, None),
            RetryDecision::RetryAfter {
                delay_ms: 2000,
                attempt: 2,
                infra: true,
            }
        );
        assert_eq!(state.current_attempt(), 2);

        // Third transient failure spills into logical budget -> exhausted (attempt 2 of 2)
        assert_eq!(state.on_failure(true, true, None), RetryDecision::Exhausted);
    }

    #[test]
    fn backoff_strategies_cap_and_retry_after_override() {
        let linear = RetryPolicy {
            max_attempts: 4,
            max_infra_retries: 0,
            backoff: BackoffStrategy::Linear,
            base_delay_ms: 100,
            max_delay_ms: 250,
        };
        assert_eq!(linear.compute_backoff_ms(0, None), 100);
        assert_eq!(linear.compute_backoff_ms(1, None), 200);
        assert_eq!(linear.compute_backoff_ms(2, None), 250);
        assert_eq!(linear.compute_backoff_ms(0, Some(50)), 50);
        assert_eq!(linear.compute_backoff_ms(0, Some(999)), 250);

        let fixed = RetryPolicy {
            backoff: BackoffStrategy::Fixed,
            base_delay_ms: 42,
            max_delay_ms: 100,
            ..RetryPolicy::default()
        };
        assert_eq!(fixed.compute_backoff_ms(0, None), 42);
        assert_eq!(fixed.compute_backoff_ms(5, None), 42);

        let exp = RetryPolicy {
            backoff: BackoffStrategy::Exponential,
            base_delay_ms: 500,
            max_delay_ms: 30_000,
            ..RetryPolicy::default()
        };
        assert_eq!(exp.compute_backoff_ms(0, None), 500);
        assert_eq!(exp.compute_backoff_ms(1, None), 1000);
        assert_eq!(exp.compute_backoff_ms(2, None), 2000);
        assert_eq!(exp.compute_backoff_ms(100, None), 30_000);
    }

    #[test]
    fn respects_should_retry_logical_veto() {
        let mut state = RetryState::new(RetryPolicy {
            max_attempts: 4,
            backoff: BackoffStrategy::Fixed,
            base_delay_ms: 5,
            max_delay_ms: 50,
            ..RetryPolicy::default()
        })
        .unwrap();

        assert_eq!(
            state.on_failure(false, true, Some(3)),
            RetryDecision::RetryAfter {
                delay_ms: 3,
                attempt: 1,
                infra: false,
            }
        );
        assert_eq!(
            state.on_failure(false, false, Some(3)),
            RetryDecision::Exhausted
        );
    }

    #[test]
    fn from_counts_initializes_exact_state_in_o1() {
        let policy = RetryPolicy {
            max_attempts: 3,
            max_infra_retries: 2,
            backoff: BackoffStrategy::Exponential,
            base_delay_ms: 100,
            max_delay_ms: 10_000,
        };
        let mut state = RetryState::from_counts(policy.clone(), 1, 2).unwrap();
        assert_eq!(state.current_attempt(), 2);
        assert_eq!(state.infra_retries(), 2);
        // Infra exhausted (2 of 2) -> spills into logical attempt 2 of 3 (delay = 100 * 2^1 = 200)
        assert_eq!(
            state.on_failure(true, true, None),
            RetryDecision::RetryAfter {
                delay_ms: 200,
                attempt: 2,
                infra: false,
            }
        );

        // Even when infra_retries > max_infra_retries, logical_attempt is NOT polluted
        let mut exact = RetryState::from_counts(policy, 0, 100_000).unwrap();
        assert_eq!(exact.current_attempt(), 1);
        assert_eq!(
            exact.on_failure(true, true, None),
            RetryDecision::RetryAfter {
                delay_ms: 100,
                attempt: 1,
                infra: false,
            }
        );
    }
}
