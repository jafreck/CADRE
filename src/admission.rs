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
    key: String,
    deadline: u64,
    cancelled: bool,
}

#[derive(Default)]
pub struct Admission {
    running: BTreeMap<u32, Grant>,
    waiting: BTreeMap<u32, Waiter>,
    cooldowns: BTreeMap<String, u64>,
}

impl Admission {
    fn available(&self) -> usize {
        PROCESS_LIMIT
            - self
                .running
                .values()
                .map(|grant| grant.slots)
                .sum::<usize>()
    }

    /// Quota waiters each need one slot; command groups run all at once.
    pub fn request(
        &mut self,
        now: u64,
        id: u32,
        slots: usize,
        quota: Option<(&str, u32)>,
    ) -> Result<Permit, Rejected> {
        if !(1..=PROCESS_LIMIT).contains(&slots) || (quota.is_some() && slots != 1) {
            return Err(Rejected::InvalidGroup);
        }
        if self.running.contains_key(&id) || self.waiting.contains_key(&id) {
            return Err(Rejected::Busy);
        }
        if let Some((key, timeout_ms)) = quota {
            // Reserve room for hints from every admitted key, even before it returns a 429.
            self.cooldowns.retain(|k, until| {
                *until > now
                    || self
                        .running
                        .values()
                        .any(|grant| grant.key.as_ref() == Some(k))
                    || self.waiting.values().any(|waiter| waiter.key == *k)
            });
            if !(1..=128).contains(&key.len())
                || (self.cooldowns.len() >= MAX_KEYS && !self.cooldowns.contains_key(key))
            {
                return Err(Rejected::QuotaLimit);
            }
            if self.cooldowns.get(key).is_some_and(|until| *until > now) {
                if self.waiting.len() >= MAX_WAITING {
                    return Err(Rejected::Busy);
                }
                self.waiting.insert(
                    id,
                    Waiter {
                        key: key.to_owned(),
                        deadline: now.saturating_add(timeout_ms.into()),
                        cancelled: false,
                    },
                );
                return Ok(Permit::Wait);
            }
        }
        if slots > self.available() {
            return Err(Rejected::Busy);
        }
        let key = quota.map(|(key, _)| key.to_owned());
        if let Some(key) = &key {
            self.cooldowns.entry(key.clone()).or_default();
        }
        self.running.insert(id, Grant { slots, key });
        Ok(Permit::Run)
    }

    pub fn cancel(&mut self, id: u32) {
        if let Some(waiter) = self.waiting.get_mut(&id) {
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

    fn next(&self) -> Option<(u64, u32)> {
        let available = self.available() > 0;
        self.waiting
            .iter()
            .map(|(&id, waiter)| {
                let at = if waiter.cancelled {
                    0
                } else if available {
                    self.cooldowns[&waiter.key].min(waiter.deadline)
                } else {
                    waiter.deadline
                };
                (at, id)
            })
            .min()
    }

    pub fn wake_at(&self) -> Option<u64> {
        self.next().map(|(at, _)| at)
    }

    /// Recheck capacity, cancellation, the original deadline and any newer hint at wakeup.
    pub fn advance(&mut self, now: u64) -> Option<(u32, Wake)> {
        let (_, id) = self.next().filter(|(at, _)| *at <= now)?;
        let waiter = self.waiting.remove(&id).unwrap();
        let action = if waiter.cancelled {
            Wake::Cancelled
        } else if waiter.deadline <= now {
            Wake::TimedOut
        } else {
            self.running.insert(
                id,
                Grant {
                    slots: 1,
                    key: Some(waiter.key),
                },
            );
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
        assert_eq!(
            admission.request(0, 1, 1, Some(("a", 1000))),
            Ok(Permit::Run)
        );
        admission.finish(10, 1, Some(100));
        admission
    }

    #[test]
    fn cooling_waiters_use_no_slots_and_cancel_even_at_wakeup() {
        let mut admission = cooling();
        for id in 2..=5 {
            assert_eq!(
                admission.request(20, id, 1, Some(("a", 500))),
                Ok(Permit::Wait)
            );
        }
        assert_eq!(
            admission.request(20, 6, 1, Some(("b", 500))),
            Ok(Permit::Run)
        );
        assert_eq!(
            admission.request(20, 7, PROCESS_LIMIT - 1, None),
            Ok(Permit::Run)
        );
        assert_eq!(admission.request(20, 8, 1, None), Err(Rejected::Busy));
        admission.finish(110, 6, None);
        assert_eq!(admission.wake_at(), Some(110));
        for id in 2..=5 {
            admission.cancel(id);
            admission.cancel(id);
            assert_eq!(admission.advance(110), Some((id, Wake::Cancelled)));
        }
        assert_eq!(admission.advance(520), None);
        assert_eq!(admission.request(520, 9, 1, None), Ok(Permit::Run));
    }

    #[test]
    fn concurrent_hints_only_extend_and_do_not_reset_the_original_deadline() {
        let mut admission = Admission::default();
        for id in 1..=3 {
            assert_eq!(
                admission.request(0, id, 1, Some(("a", 500))),
                Ok(Permit::Run)
            );
        }
        admission.finish(10, 1, Some(100));
        assert_eq!(
            admission.request(20, 4, 1, Some(("a", 200))),
            Ok(Permit::Wait)
        );
        assert_eq!(
            admission.request(20, 5, 1, Some(("a", 400))),
            Ok(Permit::Wait)
        );
        assert_eq!(admission.wake_at(), Some(110));
        admission.finish(40, 2, Some(200));
        admission.finish(50, 3, Some(1));
        assert_eq!(admission.advance(110), None);
        assert_eq!(admission.wake_at(), Some(220));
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
            admission.request(20, 2, PROCESS_LIMIT, None),
            Ok(Permit::Run)
        );
        assert_eq!(
            admission.request(20, 3, 1, Some(("a", 100))),
            Ok(Permit::Wait)
        );
        assert_eq!(
            admission.request(20, 4, 1, Some(("a", 300))),
            Ok(Permit::Wait)
        );
        assert_eq!(admission.wake_at(), Some(120));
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
            admission.request(130, 5, PROCESS_LIMIT, None),
            Err(Rejected::Busy)
        );
        admission.finish(140, 4, None);
        assert_eq!(
            admission.request(140, 6, PROCESS_LIMIT, None),
            Ok(Permit::Run)
        );
    }

    #[test]
    fn waiting_has_its_own_bound_and_groups_must_fit() {
        let mut admission = cooling();
        for id in 2..2 + MAX_WAITING as u32 {
            assert_eq!(
                admission.request(20, id, 1, Some(("a", 500))),
                Ok(Permit::Wait)
            );
        }
        assert_eq!(
            admission.request(20, 50, 1, Some(("a", 500))),
            Err(Rejected::Busy)
        );
        for size in [0, PROCESS_LIMIT + 1] {
            assert_eq!(
                admission.request(20, 51, size, None),
                Err(Rejected::InvalidGroup)
            );
        }
        assert_eq!(
            admission.request(20, 52, PROCESS_LIMIT, None),
            Ok(Permit::Run)
        );
    }
}
