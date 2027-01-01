use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::error::{AgentError, Result};

/// Thread-safe shared cooldown gate keyed by `rate_limit_key`.
///
/// Cloning a `RateLimitGate` shares the underlying cooldown table across concurrent
/// `AgentRunner` calls.
#[derive(Debug, Clone, Default)]
pub struct RateLimitGate {
    deadlines: Arc<Mutex<HashMap<String, Instant>>>,
}

impl RateLimitGate {
    /// Creates an empty `RateLimitGate`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records or extends a cooldown window for `key`.
    ///
    /// Never shortens an existing longer cooldown for the same key.
    pub fn record_cooldown(&self, key: &str, duration: Duration) {
        if duration.is_zero() || key.is_empty() {
            return;
        }
        let Some(until) = Instant::now().checked_add(duration) else {
            return;
        };
        let mut guard = self.lock_map();
        guard
            .entry(key.to_string())
            .and_modify(|existing| {
                if until > *existing {
                    *existing = until;
                }
            })
            .or_insert(until);
    }

    /// Returns the remaining cooldown duration for `key`, if active.
    pub fn remaining(&self, key: &str) -> Option<Duration> {
        let now = Instant::now();
        let mut guard = self.lock_map();
        let until = *guard.get(key)?;
        if until > now {
            Some(until - now)
        } else {
            guard.remove(key);
            None
        }
    }

    /// Clears any active cooldown for `key`.
    pub fn clear(&self, key: &str) {
        let mut guard = self.lock_map();
        guard.remove(key);
    }

    /// Waits until any active cooldown for `key` expires, returning early with
    /// `AgentErrorKind::Cancelled` if `cancel` triggers while waiting.
    pub async fn wait_if_limited(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        loop {
            if cancel.is_cancelled() {
                return Err(AgentError::cancelled(
                    "agent invocation cancelled while waiting on rate-limit cooldown",
                ));
            }
            let Some(remaining) = self.remaining(key) else {
                return Ok(());
            };
            tokio::select! {
                () = cancel.cancelled() => {
                    return Err(AgentError::cancelled(
                        "agent invocation cancelled while waiting on rate-limit cooldown",
                    ));
                }
                () = tokio::time::sleep(remaining) => {
                    // Loop to re-check in case another concurrent run extended the cooldown.
                }
            }
        }
    }

    fn lock_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        match self.deadlines.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AgentErrorKind;

    #[tokio::test]
    async fn waits_for_shared_cooldown_across_clones() {
        let gate = RateLimitGate::new();
        let shared = gate.clone();

        gate.record_cooldown("provider-a", Duration::from_millis(80));
        assert!(shared.remaining("provider-a").is_some());
        assert!(shared.remaining("provider-b").is_none());

        let start = Instant::now();
        shared
            .wait_if_limited("provider-a", &CancellationToken::new())
            .await
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(65));
        assert!(gate.remaining("provider-a").is_none());
    }

    #[tokio::test]
    async fn cancellation_aborts_cooldown_wait_immediately() {
        let gate = RateLimitGate::new();
        gate.record_cooldown("slow-key", Duration::from_secs(30));

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_clone.cancel();
        });

        let start = Instant::now();
        let err = gate.wait_if_limited("slow-key", &cancel).await.unwrap_err();
        assert_eq!(err.kind, AgentErrorKind::Cancelled);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn shorter_cooldown_does_not_shrink_existing_cooldown() {
        let gate = RateLimitGate::new();
        gate.record_cooldown("k", Duration::from_secs(10));
        gate.record_cooldown("k", Duration::from_millis(10));
        let rem = gate.remaining("k").unwrap();
        assert!(rem > Duration::from_secs(5));
    }
}
