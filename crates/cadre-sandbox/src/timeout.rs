use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::types::{TimeoutAxis, TimeoutPolicy};

/// Three-axis deadline monitor tracking wall-clock `total`, `inactivity`, and `progress`
/// timeouts concurrently with lock-free updates.
#[derive(Debug)]
pub struct ThreeAxisTimeout {
    policy: TimeoutPolicy,
    started_at: Instant,
    last_activity_ms: AtomicU64,
    last_progress_ms: AtomicU64,
    notify: Notify,
}

impl ThreeAxisTimeout {
    /// Creates a new `ThreeAxisTimeout` anchored at the current instant.
    pub fn new(policy: TimeoutPolicy) -> Arc<Self> {
        Arc::new(Self {
            policy,
            started_at: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            last_progress_ms: AtomicU64::new(0),
            notify: Notify::new(),
        })
    }

    /// Returns the underlying `TimeoutPolicy`.
    pub const fn policy(&self) -> TimeoutPolicy {
        self.policy
    }

    /// Records stream (`stdout`/`stderr`) activity, resetting the `inactivity` deadline.
    pub fn note_activity(&self) {
        let now_ms = self.elapsed_ms();
        self.last_activity_ms.fetch_max(now_ms, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Records explicit semantic progress, resetting the `progress` deadline.
    pub fn note_progress(&self) {
        let now_ms = self.elapsed_ms();
        self.last_progress_ms.fetch_max(now_ms, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Returns `true` if at least one timeout axis is configured.
    pub const fn has_any_timeout(&self) -> bool {
        self.policy.total_ms.is_some()
            || self.policy.inactivity_ms.is_some()
            || self.policy.progress_ms.is_some()
    }

    /// Returns elapsed wall-clock milliseconds since creation.
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Computes the earliest currently active deadline across all configured axes.
    pub fn next_deadline(&self) -> Option<(Instant, TimeoutAxis)> {
        let mut earliest: Option<(Instant, TimeoutAxis)> = None;

        let mut consider = |offset_ms: u64, axis: TimeoutAxis| {
            let Some(deadline) = self
                .started_at
                .checked_add(Duration::from_millis(offset_ms))
            else {
                return;
            };
            match earliest {
                Some((cur, _)) if deadline >= cur => {}
                _ => earliest = Some((deadline, axis)),
            }
        };

        if let Some(total) = self.policy.total_ms {
            consider(total, TimeoutAxis::Total);
        }
        if let Some(inactivity) = self.policy.inactivity_ms {
            let base = self.last_activity_ms.load(Ordering::SeqCst);
            consider(base.saturating_add(inactivity), TimeoutAxis::Inactivity);
        }
        if let Some(progress) = self.policy.progress_ms {
            let base = self.last_progress_ms.load(Ordering::SeqCst);
            consider(base.saturating_add(progress), TimeoutAxis::Progress);
        }

        earliest
    }

    /// Waits until any configured timeout axis expires and returns which axis fired.
    ///
    /// If no timeout axes are configured, this future pends forever.
    pub async fn wait_expired(&self) -> TimeoutAxis {
        if !self.has_any_timeout() {
            return std::future::pending().await;
        }

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let Some((deadline, axis)) = self.next_deadline() else {
                return std::future::pending().await;
            };

            let now = Instant::now();
            if now >= deadline {
                return axis;
            }

            tokio::select! {
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    // Loop to re-verify against any concurrent activity/progress reset.
                }
                () = &mut notified => {
                    // Deadline may have been pushed forward; recompute.
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn total_axis_fires_even_with_activity_and_progress() {
        let tracker = ThreeAxisTimeout::new(TimeoutPolicy {
            total_ms: Some(60),
            inactivity_ms: Some(500),
            progress_ms: Some(500),
            ..TimeoutPolicy::default()
        });

        let t = Arc::clone(&tracker);
        let pinger = tokio::spawn(async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(15)).await;
                t.note_activity();
                t.note_progress();
            }
        });

        let fired = tracker.wait_expired().await;
        pinger.abort();
        assert_eq!(fired, TimeoutAxis::Total);
    }

    #[tokio::test]
    async fn progress_updates_extend_deadline_until_stopped() {
        let tracker = ThreeAxisTimeout::new(TimeoutPolicy {
            total_ms: None,
            inactivity_ms: None,
            progress_ms: Some(60),
            ..TimeoutPolicy::default()
        });

        let t = Arc::clone(&tracker);
        let pinger = tokio::spawn(async move {
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                t.note_progress();
            }
        });

        let start = Instant::now();
        let fired = tracker.wait_expired().await;
        let elapsed = start.elapsed();
        pinger.abort();

        assert_eq!(fired, TimeoutAxis::Progress);
        assert!(
            elapsed >= Duration::from_millis(110),
            "expected progress pings to extend timeout, elapsed={elapsed:?}"
        );
    }

    #[tokio::test]
    async fn inactivity_axis_fires_when_silent() {
        let tracker = ThreeAxisTimeout::new(TimeoutPolicy {
            total_ms: Some(1_000),
            inactivity_ms: Some(50),
            progress_ms: None,
            ..TimeoutPolicy::default()
        });

        let fired = tracker.wait_expired().await;
        assert_eq!(fired, TimeoutAxis::Inactivity);
    }

    #[tokio::test]
    async fn large_timeout_values_do_not_panic_on_instant_overflow() {
        let tracker = ThreeAxisTimeout::new(TimeoutPolicy {
            total_ms: Some(u64::MAX),
            inactivity_ms: Some(u64::MAX),
            progress_ms: Some(u64::MAX),
            ..TimeoutPolicy::default()
        });
        // Must never panic regardless of platform `Instant` representation (i64 secs vs u64 ticks).
        let _ = tracker.next_deadline();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), tracker.wait_expired())
                .await
                .is_err()
        );

        // A huge axis combined with a finite axis must not panic and must fire the finite axis.
        let mixed = ThreeAxisTimeout::new(TimeoutPolicy {
            total_ms: Some(u64::MAX),
            inactivity_ms: Some(40),
            progress_ms: Some(u64::MAX),
            ..TimeoutPolicy::default()
        });
        let fired = mixed.wait_expired().await;
        assert_eq!(fired, TimeoutAxis::Inactivity);
    }
}
