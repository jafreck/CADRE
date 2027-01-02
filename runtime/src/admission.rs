//! Session-wide process grants. Times are monotonic milliseconds supplied by the caller.
use crate::PROCESS_LIMIT;
use std::collections::BTreeMap;

const MAX_WAITING: usize = 16;
const MAX_KEYS: usize = 64;

#[derive(Debug, PartialEq)]
pub enum Permit {
    Run,
    Wait,
}

#[derive(Debug, PartialEq)]
pub enum Rejected {
    InvalidGroup,
    QuotaLimit,
    Busy,
}

#[derive(Debug, PartialEq)]
pub enum Wake {
    Run { remaining_ms: u32 },
    Cancelled,
    TimedOut,
}

struct Grant {
    slots: usize,
    key: Option<String>,
}

struct Waiter {
    id: u32,
    grant: Grant,
    deadline: u64,
    cancelled: bool,
}

pub struct Admission {
    capacity: usize,
    running: BTreeMap<u32, Grant>,
    waiting: Vec<Waiter>,
    cooldowns: BTreeMap<String, u64>,
}

impl Default for Admission {
    fn default() -> Self {
        Self::new(PROCESS_LIMIT)
    }
}

impl Admission {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            running: BTreeMap::new(),
            waiting: Vec::new(),
            cooldowns: BTreeMap::new(),
        }
    }

    fn available(&self) -> usize {
        self.capacity
            - self
                .running
                .values()
                .map(|grant| grant.slots)
                .sum::<usize>()
    }

    fn ready_at(&self, key: Option<&str>) -> u64 {
        key.and_then(|k| self.cooldowns.get(k))
            .copied()
            .unwrap_or(0)
    }

    /// Groups run all at once. Only a cooling key can be bypassed in the queue.
    pub fn request(
        &mut self,
        now: u64,
        id: u32,
        slots: usize,
        timeout_ms: u32,
        quota: Option<&str>,
    ) -> Result<Permit, Rejected> {
        if !(1..=self.capacity).contains(&slots) || (quota.is_some() && slots != 1) {
            return Err(Rejected::InvalidGroup);
        }
        if self.running.contains_key(&id) || self.waiting.iter().any(|w| w.id == id) {
            return Err(Rejected::Busy);
        }
        if let Some(key) = quota {
            // Reserve room for hints from every admitted key, even before it returns a 429.
            self.cooldowns.retain(|k, until| {
                *until > now
                    || self
                        .running
                        .values()
                        .any(|grant| grant.key.as_ref() == Some(k))
                    || self.waiting.iter().any(|w| w.grant.key.as_ref() == Some(k))
            });
            if !(1..=128).contains(&key.len())
                || (self.cooldowns.len() >= MAX_KEYS && !self.cooldowns.contains_key(key))
            {
                return Err(Rejected::QuotaLimit);
            }
        }
        let wait = slots > self.available()
            || self.ready_at(quota) > now
            || self.waiting.iter().any(|w| {
                !w.cancelled && w.deadline > now && self.ready_at(w.grant.key.as_deref()) <= now
            });
        if wait && self.waiting.len() >= MAX_WAITING {
            return Err(Rejected::Busy);
        }
        let key = quota.map(str::to_owned);
        if let Some(key) = &key {
            self.cooldowns.entry(key.clone()).or_default();
        }
        let grant = Grant { slots, key };
        if wait {
            self.waiting.push(Waiter {
                id,
                grant,
                deadline: now.saturating_add(timeout_ms.into()),
                cancelled: false,
            });
            Ok(Permit::Wait)
        } else {
            self.running.insert(id, grant);
            Ok(Permit::Run)
        }
    }

    pub fn cancel(&mut self, id: u32) {
        if let Some(waiter) = self.waiting.iter_mut().find(|w| w.id == id) {
            waiter.cancelled = true;
        }
    }

    /// Called only after teardown; cancellation alone never releases a running grant.
    pub fn finish(&mut self, now: u64, id: u32, retry_after_ms: Option<u32>) {
        if let Some(grant) = self.running.remove(&id)
            && let (Some(key), Some(delay)) = (grant.key, retry_after_ms)
        {
            let until = self.cooldowns.entry(key).or_default();
            *until = (*until).max(now.saturating_add(delay.into()));
        }
    }

    fn next(&self, now: u64) -> Option<(u64, usize)> {
        let available = self.available();
        let mut blocked = false;
        self.waiting
            .iter()
            .enumerate()
            .map(|(index, waiter)| {
                let mut at = waiter.deadline;
                if waiter.cancelled {
                    at = 0;
                } else if !blocked && at > now {
                    let ready = self.ready_at(waiter.grant.key.as_deref());
                    // Keep room for the first eligible group, even if it cannot
                    // fit yet. Later cancellations and deadlines still wake us.
                    blocked = ready <= now;
                    if waiter.grant.slots <= available {
                        at = at.min(ready);
                    }
                }
                (at, index)
            })
            .min()
    }

    pub fn wake_at(&self, now: u64) -> Option<u64> {
        self.next(now).map(|(at, _)| at)
    }

    /// Recheck capacity, cancellation, the original deadline and any newer hint at wakeup.
    pub fn advance(&mut self, now: u64) -> Option<(u32, Wake)> {
        let (_, index) = self.next(now).filter(|(at, _)| *at <= now)?;
        let waiter = self.waiting.remove(index);
        let id = waiter.id;
        let action = if waiter.cancelled {
            Wake::Cancelled
        } else if waiter.deadline <= now {
            Wake::TimedOut
        } else {
            self.running.insert(id, waiter.grant);
            Wake::Run {
                remaining_ms: (waiter.deadline - now) as u32,
            }
        };
        Some((id, action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cooling() -> Admission {
        let mut admission = Admission::default();
        assert_eq!(admission.request(0, 1, 1, 1000, Some("a")), Ok(Permit::Run));
        admission.finish(10, 1, Some(100));
        admission
    }

    #[test]
    fn cooling_waiters_use_no_slots_and_cancel_even_at_wakeup() {
        let mut admission = cooling();
        for id in 2..=5 {
            assert_eq!(
                admission.request(20, id, 1, 500, Some("a")),
                Ok(Permit::Wait)
            );
        }
        assert_eq!(admission.request(20, 6, 1, 500, Some("b")), Ok(Permit::Run));
        assert_eq!(
            admission.request(20, 7, PROCESS_LIMIT - 1, 500, None),
            Ok(Permit::Run)
        );
        admission.finish(110, 6, None);
        assert_eq!(admission.wake_at(110), Some(110));
        for id in 2..=5 {
            admission.cancel(id);
            admission.cancel(id);
            assert_eq!(admission.advance(110), Some((id, Wake::Cancelled)));
        }
        assert_eq!(admission.advance(520), None);
        assert_eq!(admission.request(520, 9, 1, 500, None), Ok(Permit::Run));
    }

    #[test]
    fn concurrent_hints_only_extend_and_do_not_reset_the_original_deadline() {
        let mut admission = Admission::default();
        for id in 1..=3 {
            assert_eq!(admission.request(0, id, 1, 500, Some("a")), Ok(Permit::Run));
        }
        admission.finish(10, 1, Some(100));
        assert_eq!(
            admission.request(20, 4, 1, 200, Some("a")),
            Ok(Permit::Wait)
        );
        assert_eq!(
            admission.request(20, 5, 1, 400, Some("a")),
            Ok(Permit::Wait)
        );
        assert_eq!(admission.wake_at(20), Some(110));
        admission.finish(40, 2, Some(200));
        admission.finish(50, 3, Some(1));
        assert_eq!(admission.advance(110), None);
        assert_eq!(admission.wake_at(110), Some(220));
        assert_eq!(admission.advance(220), Some((4, Wake::TimedOut)));
        assert_eq!(admission.advance(239), None);
        assert_eq!(
            admission.advance(245),
            Some((5, Wake::Run { remaining_ms: 175 }))
        );
        assert_eq!(admission.advance(245), None);
    }

    #[test]
    fn busy_slots_defer_readmission_but_not_timeouts() {
        let mut admission = cooling();
        assert_eq!(
            admission.request(20, 2, PROCESS_LIMIT, 500, None),
            Ok(Permit::Run)
        );
        assert_eq!(
            admission.request(20, 3, 1, 100, Some("a")),
            Ok(Permit::Wait)
        );
        assert_eq!(
            admission.request(20, 4, 1, 300, Some("a")),
            Ok(Permit::Wait)
        );
        assert_eq!(admission.wake_at(20), Some(120));
        assert_eq!(admission.advance(110), None);
        assert_eq!(admission.advance(120), Some((3, Wake::TimedOut)));
        admission.cancel(2);
        assert_eq!(admission.advance(125), None);
        admission.finish(130, 2, None);
        assert_eq!(
            admission.advance(130),
            Some((4, Wake::Run { remaining_ms: 190 }))
        );
        assert_eq!(
            admission.request(130, 5, PROCESS_LIMIT, 500, None),
            Ok(Permit::Wait)
        );
        admission.finish(140, 4, None);
        assert_eq!(
            admission.advance(140),
            Some((5, Wake::Run { remaining_ms: 490 }))
        );
    }

    #[test]
    fn waiting_has_its_own_bound_and_groups_must_fit() {
        let mut admission = cooling();
        for id in 2..2 + MAX_WAITING as u32 {
            assert_eq!(
                admission.request(20, id, 1, 500, Some("a")),
                Ok(Permit::Wait)
            );
        }
        assert_eq!(
            admission.request(20, 50, 1, 500, Some("a")),
            Err(Rejected::Busy)
        );
        for size in [0, PROCESS_LIMIT + 1] {
            assert_eq!(
                admission.request(20, 51, size, 500, None),
                Err(Rejected::InvalidGroup)
            );
        }
        assert_eq!(
            admission.request(20, 52, PROCESS_LIMIT, 500, None),
            Ok(Permit::Run)
        );
        assert_eq!(admission.request(20, 53, 1, 500, None), Err(Rejected::Busy));
    }

    #[test]
    fn capacity_waiters_are_fifo_even_when_a_smaller_arrival_fits() {
        let mut admission = Admission::new(4);
        assert_eq!(admission.request(0, 1, 2, 500, None), Ok(Permit::Run));
        assert_eq!(admission.request(10, 9, 3, 300, None), Ok(Permit::Wait));
        assert_eq!(admission.request(20, 2, 1, 50, None), Ok(Permit::Wait));
        assert_eq!(admission.wake_at(20), Some(70));
        assert_eq!(admission.advance(70), Some((2, Wake::TimedOut)));
        admission.finish(80, 1, None);
        assert_eq!(admission.request(80, 3, 2, 500, None), Ok(Permit::Wait));
        assert_eq!(
            admission.advance(80),
            Some((9, Wake::Run { remaining_ms: 230 }))
        );
        assert_eq!(admission.advance(80), None);
        admission.finish(90, 9, None);
        assert_eq!(
            admission.advance(90),
            Some((3, Wake::Run { remaining_ms: 490 }))
        );
    }

    #[test]
    fn a_hint_can_defer_a_capacity_waiter_without_blocking_another_key() {
        let mut admission = Admission::default();
        assert_eq!(admission.request(0, 1, 1, 500, Some("a")), Ok(Permit::Run));
        assert_eq!(
            admission.request(0, 2, PROCESS_LIMIT - 1, 500, None),
            Ok(Permit::Run)
        );
        assert_eq!(
            admission.request(10, 3, 1, 500, Some("a")),
            Ok(Permit::Wait)
        );
        assert_eq!(
            admission.request(10, 4, 1, 500, Some("b")),
            Ok(Permit::Wait)
        );
        admission.finish(20, 1, Some(100));
        assert_eq!(
            admission.advance(20),
            Some((4, Wake::Run { remaining_ms: 490 }))
        );
        admission.finish(30, 4, None);
        assert_eq!(admission.wake_at(30), Some(120));
        assert_eq!(admission.request(120, 5, 1, 500, None), Ok(Permit::Wait));
        assert_eq!(
            admission.advance(120),
            Some((3, Wake::Run { remaining_ms: 390 }))
        );
    }
}
