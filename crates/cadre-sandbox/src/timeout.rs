//! Monotonic three-axis timeout controller (`inactivity`, `progress`, `total`)
//! with mutually exclusive cancellation vs timeout semantics.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::types::{TimeoutAxis, TimeoutPolicy};

/// Terminal trigger emitted at most once by [`ThreeAxisTimeoutController`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeoutTrigger {
    /// One of the three monotonic timeout budgets expired first.
    TimedOut { axis: TimeoutAxis, elapsed_ms: u64 },
    /// The caller explicitly cancelled execution first.
    Cancelled {
        reason: Option<String>,
        elapsed_ms: u64,
    },
}

#[derive(Debug)]
struct InnerState {
    started_at: Instant,
    inactivity_budget: Option<Duration>,
    progress_budget: Option<Duration>,
    total_deadline: Option<Instant>,
    inactivity_deadline: Option<Instant>,
    progress_deadline: Option<Instant>,
    trigger: Option<TimeoutTrigger>,
}

impl InnerState {
    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn earliest_deadline(&self) -> Option<(TimeoutAxis, Instant)> {
        let candidates = [
            self.total_deadline.map(|d| (TimeoutAxis::Total, d)),
            self.inactivity_deadline
                .map(|d| (TimeoutAxis::Inactivity, d)),
            self.progress_deadline.map(|d| (TimeoutAxis::Progress, d)),
        ];
        candidates.into_iter().flatten().min_by_key(|(_, d)| *d)
    }
}

#[derive(Debug)]
struct SharedTimeout {
    state: Mutex<InnerState>,
    notify: Notify,
}

/// Thread-safe handle for resetting inactivity/progress deadlines or cancelling execution.
#[derive(Debug, Clone)]
pub struct ProgressHandle {
    shared: Arc<SharedTimeout>,
}

impl ProgressHandle {
    /// Reset the monotonic inactivity deadline (called whenever stdout/stderr emits bytes).
    pub fn note_activity(&self) {
        let mut guard = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.trigger.is_some() {
            return;
        }
        if let Some(budget) = guard.inactivity_budget {
            guard.inactivity_deadline = Some(Instant::now() + budget);
            drop(guard);
            self.shared.notify.notify_waiters();
        }
    }

    /// Reset the monotonic progress deadline (called on meaningful progress events).
    pub fn note_progress(&self) {
        let mut guard = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.trigger.is_some() {
            return;
        }
        if let Some(budget) = guard.progress_budget {
            guard.progress_deadline = Some(Instant::now() + budget);
            drop(guard);
            self.shared.notify.notify_waiters();
        }
    }

    /// Cancel execution with an optional reason.
    ///
    /// Mutually exclusive with timeouts: returns `true` iff cancellation was the
    /// first trigger recorded; returns `false` if already timed out or cancelled.
    pub fn cancel(&self, reason: Option<String>) -> bool {
        let mut guard = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.trigger.is_some() {
            return false;
        }
        let elapsed_ms = guard.elapsed_ms();
        guard.trigger = Some(TimeoutTrigger::Cancelled { reason, elapsed_ms });
        drop(guard);
        self.shared.notify.notify_waiters();
        true
    }

    /// Return the winning trigger (`TimedOut` or `Cancelled`) if already resolved.
    pub fn trigger(&self) -> Option<TimeoutTrigger> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .trigger
            .clone()
    }

    /// Monotonic elapsed milliseconds since the controller started.
    pub fn elapsed_ms(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .elapsed_ms()
    }
}

/// Tracks three independent monotonic timeout axes (`inactivity`, `progress`, `total`)
/// using `tokio::time::Instant`, immune to wall-clock jumps.
#[derive(Debug)]
pub struct ThreeAxisTimeoutController {
    shared: Arc<SharedTimeout>,
}

fn normalize_budget(value: Option<Duration>) -> Option<Duration> {
    value.filter(|d| !d.is_zero())
}

impl ThreeAxisTimeoutController {
    /// Start a new controller armed from `Instant::now()`.
    pub fn new(policy: TimeoutPolicy) -> Self {
        let now = Instant::now();
        let total = normalize_budget(policy.total);
        let inactivity = normalize_budget(policy.inactivity);
        let progress = normalize_budget(policy.progress);
        Self {
            shared: Arc::new(SharedTimeout {
                state: Mutex::new(InnerState {
                    started_at: now,
                    inactivity_budget: inactivity,
                    progress_budget: progress,
                    total_deadline: total.map(|d| now + d),
                    inactivity_deadline: inactivity.map(|d| now + d),
                    progress_deadline: progress.map(|d| now + d),
                    trigger: None,
                }),
                notify: Notify::new(),
            }),
        }
    }

    /// Obtain a cloneable, thread-safe [`ProgressHandle`].
    pub fn handle(&self) -> ProgressHandle {
        ProgressHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Monotonic elapsed milliseconds since the controller started.
    pub fn elapsed_ms(&self) -> u64 {
        self.handle().elapsed_ms()
    }

    /// Return the winning trigger if one has already fired.
    pub fn trigger(&self) -> Option<TimeoutTrigger> {
        self.handle().trigger()
    }

    /// Await the first timeout expiration or explicit cancellation.
    ///
    /// Guarantees mutual exclusion: once either `TimedOut` or `Cancelled` is
    /// recorded, subsequent timeout checks or `cancel()` calls will not overwrite it.
    pub async fn wait_for_trigger(&self) -> TimeoutTrigger {
        loop {
            // Pin and enable the notification waiter BEFORE inspecting state so a
            // concurrent `notify_waiters()` between unlock and first poll can never be lost.
            let mut notified = std::pin::pin!(self.shared.notify.notified());
            notified.as_mut().enable();
            let earliest = {
                let mut guard = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(existing) = guard.trigger.clone() {
                    return existing;
                }
                let earliest = guard.earliest_deadline();
                if let Some((axis, deadline)) = earliest
                    && Instant::now() >= deadline
                {
                    let trigger = TimeoutTrigger::TimedOut {
                        axis,
                        elapsed_ms: guard.elapsed_ms(),
                    };
                    guard.trigger = Some(trigger.clone());
                    return trigger;
                }
                earliest
            };

            match earliest {
                Some((_, deadline)) => {
                    tokio::select! {
                        biased;
                        () = notified => {}
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                }
                None => {
                    notified.await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn inactivity_axis_resets_on_activity_and_fires_when_idle() {
        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::from_millis(
            Some(5_000),
            Some(1_000),
            None,
        ));
        let handle = ctrl.handle();

        let waiter = tokio::spawn(async move { ctrl.wait_for_trigger().await });

        tokio::time::advance(Duration::from_millis(700)).await;
        tokio::task::yield_now().await;
        handle.note_activity();

        tokio::time::advance(Duration::from_millis(700)).await;
        tokio::task::yield_now().await;
        assert!(handle.trigger().is_none());

        tokio::time::advance(Duration::from_millis(400)).await;
        let trigger = waiter.await.unwrap();
        assert!(matches!(
            trigger,
            TimeoutTrigger::TimedOut {
                axis: TimeoutAxis::Inactivity,
                ..
            }
        ));
        // Cancel after timeout must not overwrite timed_out.
        assert!(!handle.cancel(Some("too late".to_owned())));
        assert!(matches!(
            handle.trigger(),
            Some(TimeoutTrigger::TimedOut {
                axis: TimeoutAxis::Inactivity,
                ..
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn progress_axis_fires_despite_inactivity_resets_until_note_progress() {
        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::from_millis(
            Some(10_000),
            Some(1_000),
            Some(2_000),
        ));
        let handle = ctrl.handle();
        let waiter = tokio::spawn(async move { ctrl.wait_for_trigger().await });

        // Keep emitting activity every 600ms without noting progress.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_millis(600)).await;
            tokio::task::yield_now().await;
            handle.note_activity();
        }
        tokio::time::advance(Duration::from_millis(300)).await;
        let trigger = waiter.await.unwrap();
        assert!(matches!(
            trigger,
            TimeoutTrigger::TimedOut {
                axis: TimeoutAxis::Progress,
                ..
            }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn total_budget_fires_even_when_progress_keeps_resetting() {
        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::from_millis(
            Some(2_500),
            Some(1_500),
            Some(1_500),
        ));
        let handle = ctrl.handle();
        let waiter = tokio::spawn(async move { ctrl.wait_for_trigger().await });

        for _ in 0..2 {
            tokio::time::advance(Duration::from_millis(1_000)).await;
            tokio::task::yield_now().await;
            handle.note_activity();
            handle.note_progress();
        }
        tokio::time::advance(Duration::from_millis(600)).await;
        let trigger = waiter.await.unwrap();
        assert!(matches!(
            trigger,
            TimeoutTrigger::TimedOut {
                axis: TimeoutAxis::Total,
                ..
            }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_is_mutually_exclusive_with_timeout() {
        let ctrl =
            ThreeAxisTimeoutController::new(TimeoutPolicy::from_millis(Some(1_000), None, None));
        let handle = ctrl.handle();
        let waiter = tokio::spawn(async move { ctrl.wait_for_trigger().await });

        tokio::time::advance(Duration::from_millis(200)).await;
        assert!(handle.cancel(Some("user aborted".to_owned())));
        // Second cancel returns false and preserves first reason.
        assert!(!handle.cancel(Some("second".to_owned())));

        let trigger = waiter.await.unwrap();
        assert!(matches!(
            trigger,
            TimeoutTrigger::Cancelled {
                reason: Some(ref r),
                ..
            } if r == "user aborted"
        ));
    }

    #[tokio::test]
    async fn cancel_wakes_wait_for_trigger_with_default_policy() {
        let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
        let handle = ctrl.handle();
        let waiter = tokio::spawn(async move { ctrl.wait_for_trigger().await });

        tokio::task::yield_now().await;
        assert!(handle.cancel(Some("no-deadline cancel".to_owned())));

        let trigger = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("wait_for_trigger hung after cancel with TimeoutPolicy::default()")
            .unwrap();
        assert!(matches!(
            trigger,
            TimeoutTrigger::Cancelled {
                reason: Some(ref r),
                ..
            } if r == "no-deadline cancel"
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_cancel_racing_wait_for_trigger_never_deadlocks() {
        use std::sync::Barrier;

        for iter in 0..200 {
            let ctrl = ThreeAxisTimeoutController::new(TimeoutPolicy::default());
            let handle = ctrl.handle();
            let barrier = Arc::new(Barrier::new(2));
            let b2 = Arc::clone(&barrier);

            let cancel_thread = std::thread::spawn(move || {
                b2.wait();
                handle.cancel(Some(format!("race-{iter}")));
            });

            let waiter = tokio::spawn(async move {
                barrier.wait();
                ctrl.wait_for_trigger().await
            });

            let trigger = tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap_or_else(|_| panic!("lost wakeup deadlock on iteration {iter}"))
                .unwrap();
            cancel_thread.join().unwrap();

            assert!(matches!(
                trigger,
                TimeoutTrigger::Cancelled {
                    reason: Some(ref r),
                    ..
                } if r == &format!("race-{iter}")
            ));
        }
    }
}
