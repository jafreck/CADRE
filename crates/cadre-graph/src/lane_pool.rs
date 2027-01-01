//! Standalone top-level deterministic `LanePool` state machine.
//!
//! Shared across multiple concurrent [`crate::engine::RunEngine`] instances and
//! standalone `acquire_slot()` / `run_slot()` callers. Enforces:
//! - Named concurrency lanes with validated capacities (`>= 1` or unbounded).
//! - No `slots: 0` bypass (every request requires `slots >= 1`).
//! - 100% deterministic exact-decimal critical-path priority ordering.
//! - Head-of-line multi-slot reservation (preventing starvation of multi-slot waiters).
//! - Atomic batch submission and release-with-handoff.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::dag::ExactDecimal;
use crate::error::{GraphError, GraphResult};

/// Default lane name used when a task or caller does not specify a lane.
pub const DEFAULT_LANE: &str = "default";

/// Unique identifier for a queued or granted slot request.
pub type WaiterId = u64;

/// Unique identifier for an active slot lease.
pub type LeaseId = u64;

/// Priority metrics driving deterministic waiter ranking inside a lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotPriority {
    /// Approximate `f64` critical-path tail (used when exact decimal is not provided).
    pub critical_path_tail: f64,
    /// Remaining serial hop count from this node through its descendants.
    pub remaining_serial_steps: usize,
    /// Count of transitive downstream dependents.
    pub downstream_count: usize,
    /// Own node weight.
    pub weight: f64,
    /// Monotonic declaration/enqueue order tie-breaker (lower wins).
    pub declaration_order: u64,
    /// Optional exact critical-path tail decimal string (e.g. `"30000000000000004e-17"` or integer+scale).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_tail: Option<ExactDecimalWire>,
    /// Optional exact own weight decimal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_weight: Option<ExactDecimalWire>,
}

/// Serializable wire representation of an [`ExactDecimal`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExactDecimalWire {
    /// Base-10 integer coefficient string.
    pub coefficient: String,
    /// Decimal places scale.
    pub places: u32,
}

impl From<&ExactDecimal> for ExactDecimalWire {
    fn from(value: &ExactDecimal) -> Self {
        Self {
            coefficient: value.coefficient.to_string(),
            places: value.places,
        }
    }
}

impl ExactDecimalWire {
    /// Convert back to [`ExactDecimal`].
    pub fn to_exact_decimal(&self) -> GraphResult<ExactDecimal> {
        let coefficient = self
            .coefficient
            .parse::<num_bigint::BigInt>()
            .map_err(|_| {
                GraphError::NonFiniteValue(format!(
                    "invalid exact decimal coefficient '{}'",
                    self.coefficient
                ))
            })?;
        if coefficient.sign() == num_bigint::Sign::Minus {
            return Err(GraphError::NonFiniteValue(format!(
                "exact decimal coefficient must be non-negative (received '{}')",
                self.coefficient
            )));
        }
        Ok(ExactDecimal {
            coefficient,
            places: self.places,
        })
    }
}

impl SlotPriority {
    /// Create a priority entry for a standalone slot request with weight `weight`.
    pub fn standalone(weight: f64, declaration_order: u64) -> GraphResult<Self> {
        let exact = ExactDecimal::from_f64(weight)?;
        Ok(Self {
            critical_path_tail: weight,
            remaining_serial_steps: 1,
            downstream_count: 0,
            weight,
            declaration_order,
            exact_tail: Some(ExactDecimalWire::from(&exact)),
            exact_weight: Some(ExactDecimalWire::from(&exact)),
        })
    }

    fn resolve_exact(&self) -> GraphResult<(ExactDecimal, ExactDecimal)> {
        let tail = match &self.exact_tail {
            Some(wire) => wire.to_exact_decimal()?,
            None => ExactDecimal::from_f64(self.critical_path_tail)?,
        };
        let weight = match &self.exact_weight {
            Some(wire) => wire.to_exact_decimal()?,
            None => ExactDecimal::from_f64(self.weight)?,
        };
        Ok((tail, weight))
    }
}

/// Configuration for initializing a [`LanePool`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanePoolConfig {
    /// Default lane capacity (`None` means unbounded).
    #[serde(default)]
    pub default_concurrency: Option<u32>,
    /// Named lanes mapped to their capacity (`None` means unbounded).
    #[serde(default)]
    pub lanes: IndexMap<String, Option<u32>>,
}

impl LanePoolConfig {
    /// Create a pool with a single `"default"` lane of the given capacity.
    pub fn with_concurrency(capacity: u32) -> Self {
        Self {
            default_concurrency: Some(capacity),
            lanes: IndexMap::new(),
        }
    }

    /// Create a pool with named lanes (and an unbounded `"default"` lane if omitted).
    pub fn with_lanes<I, S>(lanes: I) -> Self
    where
        I: IntoIterator<Item = (S, Option<u32>)>,
        S: Into<String>,
    {
        Self {
            default_concurrency: None,
            lanes: lanes.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        }
    }
}

/// Normalize an optional floating-point capacity (as received from JS/JSON) into
/// `Option<u32>` (`None` = unbounded, `Some(n >= 1)` = bounded).
pub fn normalize_capacity_f64(value: Option<f64>) -> GraphResult<Option<u32>> {
    match value {
        None => Ok(None),
        Some(v) if v.is_infinite() && v.is_sign_positive() => Ok(None),
        Some(v) if !v.is_finite() || v < 1.0 => Err(GraphError::InvalidSlots(format!(
            "Scheduler lane capacity must be >= 1 or Infinity (received {v})"
        ))),
        Some(v) => {
            let floored = v.floor();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            if floored > f64::from(u32::MAX) {
                Ok(Some(u32::MAX))
            } else {
                Ok(Some(floored as u32))
            }
        }
    }
}

/// Request to acquire `slots` from a named lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotRequest {
    /// Target lane name (defaults to `"default"` if empty).
    #[serde(default = "default_lane_name")]
    pub lane: String,
    /// Number of slots required (must be `>= 1` and `<= lane capacity`).
    #[serde(default = "default_slots")]
    pub slots: u32,
    /// Priority metrics used for deterministic lane ordering.
    pub priority: SlotPriority,
    /// Optional caller tag (e.g. execution path) echoed back in [`SlotLease`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

fn default_lane_name() -> String {
    DEFAULT_LANE.to_owned()
}

const fn default_slots() -> u32 {
    1
}

/// Active slot lease granted by [`LanePool`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotLease {
    /// Waiter ID corresponding to the original request.
    pub waiter_id: WaiterId,
    /// Lease ID to pass to [`LanePool::release_slot`].
    pub lease_id: LeaseId,
    /// Lane from which slots were granted.
    pub lane: String,
    /// Number of slots held by this lease.
    pub slots: u32,
    /// Optional caller tag from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

/// Immediate outcome of [`LanePool::request_slot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SlotRequestOutcome {
    /// Slots were available immediately and granted.
    Granted {
        /// Newly granted slot lease.
        lease: SlotLease,
    },
    /// Request was queued pending capacity or head-of-line reservation.
    Queued {
        /// Waiter ID that will match a future [`SlotLease::waiter_id`].
        waiter_id: WaiterId,
    },
}

/// Outcome of [`LanePool::submit_batch`] or [`LanePool::release_and_submit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchSubmitResult {
    /// Assigned waiter IDs in the same order as the input requests.
    pub waiter_ids: Vec<WaiterId>,
    /// Leases granted immediately after atomic batch drain.
    pub granted: Vec<SlotLease>,
}

/// Outcome of [`LanePool::cancel_waiter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelWaiterResult {
    /// `true` if a queued waiter with the given ID was found and removed.
    pub cancelled: bool,
    /// Any leases unlocked because cancelling a head-of-line waiter unblocked subsequent waiters.
    pub granted: Vec<SlotLease>,
}

/// Point-in-time snapshot of a lane's capacity and utilization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneStats {
    /// Lane capacity (`None` = unbounded).
    pub capacity: Option<u32>,
    /// Currently leased slots.
    pub active_slots: u32,
    /// Number of queued waiters.
    pub queued: usize,
}

#[derive(Debug, Clone)]
struct QueuedWaiter {
    waiter_id: WaiterId,
    lane: String,
    slots: u32,
    exact_tail: ExactDecimal,
    remaining_serial_steps: usize,
    downstream_count: usize,
    exact_weight: ExactDecimal,
    declaration_order: u64,
    tag: Option<String>,
}

impl QueuedWaiter {
    /// Compare priority: returns `Ordering::Less` if `self` has HIGHER priority than `other`.
    fn cmp_priority(&self, other: &Self) -> Ordering {
        other
            .exact_tail
            .cmp(&self.exact_tail)
            .then_with(|| {
                other
                    .remaining_serial_steps
                    .cmp(&self.remaining_serial_steps)
            })
            .then_with(|| other.downstream_count.cmp(&self.downstream_count))
            .then_with(|| other.exact_weight.cmp(&self.exact_weight))
            .then_with(|| self.declaration_order.cmp(&other.declaration_order))
            .then_with(|| self.waiter_id.cmp(&other.waiter_id))
    }
}

#[derive(Debug, Clone)]
struct ActiveLease {
    lane: String,
    slots: u32,
}

#[derive(Debug, Clone)]
struct LaneState {
    capacity: Option<u32>,
    active_slots: u32,
    waiters: Vec<QueuedWaiter>,
}

impl LaneState {
    fn can_fit(&self, slots: u32) -> bool {
        match self.capacity {
            None => true,
            Some(cap) => self.active_slots.saturating_add(slots) <= cap,
        }
    }

    fn available_slots(&self) -> Option<u32> {
        self.capacity
            .map(|cap| cap.saturating_sub(self.active_slots))
    }
}

/// Pure synchronous multi-lane slot scheduler with head-of-line multi-slot reservation.
#[derive(Debug, Clone)]
pub struct LanePool {
    lanes: IndexMap<String, LaneState>,
    active_leases: HashMap<LeaseId, ActiveLease>,
    waiter_lanes: HashMap<WaiterId, String>,
    next_id: u64,
}

impl Default for LanePool {
    fn default() -> Self {
        Self::new(LanePoolConfig::default()).expect("default lane config is valid")
    }
}

impl LanePool {
    /// Construct a new [`LanePool`] validating all lane capacities (`>= 1` when bounded).
    #[tracing::instrument(skip_all, fields(lane_count = config.lanes.len()))]
    pub fn new(config: LanePoolConfig) -> GraphResult<Self> {
        let mut lanes = IndexMap::new();
        for (name, cap) in config.lanes {
            validate_lane_capacity(&name, cap)?;
            lanes.insert(
                name,
                LaneState {
                    capacity: cap,
                    active_slots: 0,
                    waiters: Vec::new(),
                },
            );
        }
        if !lanes.contains_key(DEFAULT_LANE) {
            validate_lane_capacity(DEFAULT_LANE, config.default_concurrency)?;
            lanes.insert(
                DEFAULT_LANE.to_owned(),
                LaneState {
                    capacity: config.default_concurrency,
                    active_slots: 0,
                    waiters: Vec::new(),
                },
            );
        }
        Ok(Self {
            lanes,
            active_leases: HashMap::new(),
            waiter_lanes: HashMap::new(),
            next_id: 1,
        })
    }

    /// Check whether a named lane exists in this pool.
    pub fn has_lane(&self, lane: &str) -> bool {
        self.lanes.contains_key(lane)
    }

    /// Configured lane names in declaration order.
    pub fn lane_names(&self) -> Vec<&str> {
        self.lanes.keys().map(String::as_str).collect()
    }

    /// Capacity of a named lane (`None` means unbounded).
    pub fn lane_capacity(&self, lane: &str) -> GraphResult<Option<u32>> {
        Ok(self.get_lane(lane)?.capacity)
    }

    /// Remaining available slots in a named lane (`None` means unbounded).
    pub fn available_slots(&self, lane: &str) -> GraphResult<Option<u32>> {
        Ok(self.get_lane(lane)?.available_slots())
    }

    /// Utilization statistics for a named lane.
    pub fn lane_stats(&self, lane: &str) -> GraphResult<LaneStats> {
        let state = self.get_lane(lane)?;
        Ok(LaneStats {
            capacity: state.capacity,
            active_slots: state.active_slots,
            queued: state.waiters.len(),
        })
    }

    /// Validate that a `(lane, slots)` request is structurally admissible by this pool.
    pub fn validate_request_bounds(&self, lane: &str, slots: u32) -> GraphResult<()> {
        let lane_name = if lane.is_empty() { DEFAULT_LANE } else { lane };
        let state = self.get_lane(lane_name)?;
        if slots == 0 {
            return Err(GraphError::InvalidSlots(format!(
                "Requested slots for lane '{lane_name}' must be >= 1 (received 0; slots: 0 bypass is not supported)"
            )));
        }
        if let Some(cap) = state.capacity
            && slots > cap
        {
            return Err(GraphError::InvalidSlots(format!(
                "Requested slots ({slots}) exceeds lane '{lane_name}' capacity ({cap})"
            )));
        }
        Ok(())
    }

    /// Request slots from a lane. Grants immediately if uncontended and capacity permits;
    /// otherwise enqueues the waiter and returns its [`WaiterId`].
    pub fn request_slot(&mut self, request: SlotRequest) -> GraphResult<SlotRequestOutcome> {
        let result = self.submit_batch(vec![request])?;
        let waiter_id = result.waiter_ids[0];
        if let Some(lease) = result
            .granted
            .into_iter()
            .find(|lease| lease.waiter_id == waiter_id)
        {
            Ok(SlotRequestOutcome::Granted { lease })
        } else {
            Ok(SlotRequestOutcome::Queued { waiter_id })
        }
    }

    /// Atomically validate and enqueue a batch of slot requests before draining affected lanes,
    /// ensuring all requests in the batch compete fairly by exact priority.
    pub fn submit_batch(&mut self, requests: Vec<SlotRequest>) -> GraphResult<BatchSubmitResult> {
        // Phase 1: Validate every request upfront so the batch is atomic on error.
        let mut prepared = Vec::with_capacity(requests.len());
        for req in requests {
            let lane_name = if req.lane.is_empty() {
                DEFAULT_LANE.to_owned()
            } else {
                req.lane
            };
            self.validate_request_bounds(&lane_name, req.slots)?;
            let (exact_tail, exact_weight) = req.priority.resolve_exact()?;
            prepared.push((
                lane_name,
                req.slots,
                req.priority,
                exact_tail,
                exact_weight,
                req.tag,
            ));
        }

        // Phase 2: Enqueue all waiters.
        let mut waiter_ids = Vec::with_capacity(prepared.len());
        let mut touched_lanes: Vec<String> = Vec::new();
        let mut seen_lanes: HashSet<String> = HashSet::new();

        for (lane_name, slots, priority, exact_tail, exact_weight, tag) in prepared {
            let waiter_id = self.alloc_id();
            waiter_ids.push(waiter_id);
            self.waiter_lanes.insert(waiter_id, lane_name.clone());
            if seen_lanes.insert(lane_name.clone()) {
                touched_lanes.push(lane_name.clone());
            }
            let lane = self
                .lanes
                .get_mut(&lane_name)
                .expect("validated lane exists");
            lane.waiters.push(QueuedWaiter {
                waiter_id,
                lane: lane_name,
                slots,
                exact_tail,
                remaining_serial_steps: priority.remaining_serial_steps,
                downstream_count: priority.downstream_count,
                exact_weight,
                declaration_order: priority.declaration_order,
                tag,
            });
        }

        // Phase 3: Drain each affected lane deterministically.
        let mut granted = Vec::new();
        for lane_name in touched_lanes {
            self.drain_lane(&lane_name, &mut granted);
        }

        Ok(BatchSubmitResult {
            waiter_ids,
            granted,
        })
    }

    /// Release an active lease (idempotent if already released) and drain its lane,
    /// returning any newly granted leases.
    pub fn release_slot(&mut self, lease_id: LeaseId) -> Vec<SlotLease> {
        let Some(active) = self.active_leases.remove(&lease_id) else {
            return Vec::new();
        };
        if let Some(lane) = self.lanes.get_mut(&active.lane) {
            lane.active_slots = lane.active_slots.saturating_sub(active.slots);
        }
        let mut granted = Vec::new();
        self.drain_lane(&active.lane, &mut granted);
        granted
    }

    /// Atomic frontier handoff: enqueue newly ready successor requests BEFORE releasing
    /// the finishing lease so successors compete atomically with queued waiters.
    pub fn release_and_submit(
        &mut self,
        lease_id: LeaseId,
        requests: Vec<SlotRequest>,
    ) -> GraphResult<BatchSubmitResult> {
        // Validate upfront before mutating any state.
        let mut prepared = Vec::with_capacity(requests.len());
        for req in requests {
            let lane_name = if req.lane.is_empty() {
                DEFAULT_LANE.to_owned()
            } else {
                req.lane
            };
            self.validate_request_bounds(&lane_name, req.slots)?;
            let (exact_tail, exact_weight) = req.priority.resolve_exact()?;
            prepared.push((
                lane_name,
                req.slots,
                req.priority,
                exact_tail,
                exact_weight,
                req.tag,
            ));
        }

        let mut waiter_ids = Vec::with_capacity(prepared.len());
        let mut touched_lanes: Vec<String> = Vec::new();
        let mut seen_lanes: HashSet<String> = HashSet::new();

        for (lane_name, slots, priority, exact_tail, exact_weight, tag) in prepared {
            let waiter_id = self.alloc_id();
            waiter_ids.push(waiter_id);
            self.waiter_lanes.insert(waiter_id, lane_name.clone());
            if seen_lanes.insert(lane_name.clone()) {
                touched_lanes.push(lane_name.clone());
            }
            let lane = self
                .lanes
                .get_mut(&lane_name)
                .expect("validated lane exists");
            lane.waiters.push(QueuedWaiter {
                waiter_id,
                lane: lane_name,
                slots,
                exact_tail,
                remaining_serial_steps: priority.remaining_serial_steps,
                downstream_count: priority.downstream_count,
                exact_weight,
                declaration_order: priority.declaration_order,
                tag,
            });
        }

        if let Some(active) = self.active_leases.remove(&lease_id) {
            if let Some(lane) = self.lanes.get_mut(&active.lane) {
                lane.active_slots = lane.active_slots.saturating_sub(active.slots);
            }
            if seen_lanes.insert(active.lane.clone()) {
                touched_lanes.push(active.lane);
            }
        }

        let mut granted = Vec::new();
        for lane_name in touched_lanes {
            self.drain_lane(&lane_name, &mut granted);
        }

        Ok(BatchSubmitResult {
            waiter_ids,
            granted,
        })
    }

    /// Cancel a queued waiter. If cancelling it unblocks head-of-line reservation,
    /// drains the lane and returns newly granted leases.
    pub fn cancel_waiter(&mut self, waiter_id: WaiterId) -> CancelWaiterResult {
        let Some(lane_name) = self.waiter_lanes.remove(&waiter_id) else {
            return CancelWaiterResult {
                cancelled: false,
                granted: Vec::new(),
            };
        };
        let mut removed = false;
        if let Some(lane) = self.lanes.get_mut(&lane_name)
            && let Some(pos) = lane.waiters.iter().position(|w| w.waiter_id == waiter_id)
        {
            lane.waiters.remove(pos);
            removed = true;
        }
        let mut granted = Vec::new();
        if removed {
            self.drain_lane(&lane_name, &mut granted);
        }
        CancelWaiterResult {
            cancelled: removed,
            granted,
        }
    }

    /// Update a queued waiter's priority (e.g. after dynamic control splicing recomputes
    /// critical-path metrics) and drain its lane in case head-of-line order changed.
    pub fn update_waiter_priority(
        &mut self,
        waiter_id: WaiterId,
        priority: &SlotPriority,
    ) -> GraphResult<Vec<SlotLease>> {
        let (exact_tail, exact_weight) = priority.resolve_exact()?;
        let Some(lane_name) = self.waiter_lanes.get(&waiter_id).cloned() else {
            return Ok(Vec::new());
        };
        if let Some(lane) = self.lanes.get_mut(&lane_name)
            && let Some(waiter) = lane.waiters.iter_mut().find(|w| w.waiter_id == waiter_id)
        {
            waiter.exact_tail = exact_tail;
            waiter.exact_weight = exact_weight;
            waiter.remaining_serial_steps = priority.remaining_serial_steps;
            waiter.downstream_count = priority.downstream_count;
            waiter.declaration_order = priority.declaration_order;
        }
        let mut granted = Vec::new();
        self.drain_lane(&lane_name, &mut granted);
        Ok(granted)
    }

    /// Total number of slots currently leased across all lanes.
    pub fn total_active_slots(&self) -> u32 {
        self.lanes.values().map(|l| l.active_slots).sum()
    }

    /// Total number of queued waiters across all lanes.
    pub fn total_queued(&self) -> usize {
        self.lanes.values().map(|l| l.waiters.len()).sum()
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).expect("id counter overflow");
        id
    }

    fn get_lane(&self, lane: &str) -> GraphResult<&LaneState> {
        self.lanes.get(lane).ok_or_else(|| {
            let configured: Vec<&str> = self.lanes.keys().map(String::as_str).collect();
            GraphError::InvalidLane(format!(
                "Unknown scheduler lane '{lane}'. Configured lanes: {}",
                configured.join(", ")
            ))
        })
    }

    fn drain_lane(&mut self, lane_name: &str, granted: &mut Vec<SlotLease>) {
        loop {
            let best_idx = {
                let Some(lane) = self.lanes.get(lane_name) else {
                    return;
                };
                if lane.waiters.is_empty() {
                    return;
                }
                let mut best = 0usize;
                for i in 1..lane.waiters.len() {
                    if lane.waiters[i].cmp_priority(&lane.waiters[best]) == Ordering::Less {
                        best = i;
                    }
                }
                // Head-of-line reservation: if the highest-priority waiter needs more slots
                // than currently available, wait for active slots to drain instead of
                // starving it with lower-priority smaller requests.
                if !lane.can_fit(lane.waiters[best].slots) {
                    return;
                }
                best
            };

            let lease_id = self.alloc_id();
            let waiter = {
                let lane = self.lanes.get_mut(lane_name).expect("lane exists");
                let waiter = lane.waiters.remove(best_idx);
                lane.active_slots = lane
                    .active_slots
                    .checked_add(waiter.slots)
                    .expect("active_slots overflow");
                waiter
            };
            self.waiter_lanes.remove(&waiter.waiter_id);
            self.active_leases.insert(
                lease_id,
                ActiveLease {
                    lane: waiter.lane.clone(),
                    slots: waiter.slots,
                },
            );
            granted.push(SlotLease {
                waiter_id: waiter.waiter_id,
                lease_id,
                lane: waiter.lane,
                slots: waiter.slots,
                tag: waiter.tag,
            });
        }
    }
}

fn validate_lane_capacity(name: &str, capacity: Option<u32>) -> GraphResult<()> {
    if let Some(0) = capacity {
        return Err(GraphError::InvalidSlots(format!(
            "Scheduler lane '{name}' capacity must be >= 1 (received 0)"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(lane: &str, slots: u32, tail: f64, decl: u64, tag: &str) -> SlotRequest {
        let mut p = SlotPriority::standalone(tail, decl).unwrap();
        p.critical_path_tail = tail;
        SlotRequest {
            lane: lane.to_owned(),
            slots,
            priority: p,
            tag: Some(tag.to_owned()),
        }
    }

    #[test]
    fn validates_lane_capacities_and_slot_bounds() {
        assert_eq!(
            LanePool::new(LanePoolConfig::with_concurrency(0))
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SLOTS"
        );
        assert_eq!(
            normalize_capacity_f64(Some(0.0)).unwrap_err().code(),
            "GRAPH_INVALID_SLOTS"
        );
        assert_eq!(
            normalize_capacity_f64(Some(-2.0)).unwrap_err().code(),
            "GRAPH_INVALID_SLOTS"
        );
        assert_eq!(
            normalize_capacity_f64(Some(f64::NAN)).unwrap_err().code(),
            "GRAPH_INVALID_SLOTS"
        );
        assert_eq!(normalize_capacity_f64(Some(f64::INFINITY)).unwrap(), None);
        assert_eq!(normalize_capacity_f64(Some(3.9)).unwrap(), Some(3));

        let mut pool = LanePool::new(LanePoolConfig::with_lanes([("fast", Some(2))])).unwrap();
        assert_eq!(pool.lane_capacity("default").unwrap(), None);
        assert_eq!(pool.lane_capacity("fast").unwrap(), Some(2));
        assert_eq!(
            pool.lane_capacity("unknown").unwrap_err().code(),
            "GRAPH_INVALID_LANE"
        );
        // slots: 0 is forbidden in v1.0
        assert_eq!(
            pool.request_slot(req("fast", 0, 1.0, 1, "zero"))
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SLOTS"
        );
        // slots > capacity is forbidden
        assert_eq!(
            pool.request_slot(req("fast", 3, 1.0, 1, "too-big"))
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SLOTS"
        );
    }

    #[test]
    fn enforces_head_of_line_multi_slot_reservation_and_cancel_drain() {
        let mut pool = LanePool::new(LanePoolConfig::with_lanes([("compute", Some(2))])).unwrap();

        // Acquire 1 of 2 slots
        let SlotRequestOutcome::Granted { lease: hold } = pool
            .request_slot(req("compute", 1, 1.0, 1, "hold"))
            .unwrap()
        else {
            panic!("expected immediate grant");
        };
        assert_eq!(pool.available_slots("compute").unwrap(), Some(1));

        // High-priority 2-slot waiter queues; lower-priority 1-slot waiter MUST wait behind it!
        let SlotRequestOutcome::Queued {
            waiter_id: heavy_id,
        } = pool
            .request_slot(req("compute", 2, 10.0, 2, "heavy-2slot"))
            .unwrap()
        else {
            panic!("heavy-2slot must queue while 1 slot is active");
        };
        let SlotRequestOutcome::Queued {
            waiter_id: light_id,
        } = pool
            .request_slot(req("compute", 1, 1.0, 3, "light-1slot"))
            .unwrap()
        else {
            panic!("light-1slot must wait behind head-of-line heavy-2slot");
        };
        assert_eq!(pool.lane_stats("compute").unwrap().queued, 2);

        // If heavy-2slot is cancelled, light-1slot immediately unblocks!
        let cancel_res = pool.cancel_waiter(heavy_id);
        assert!(cancel_res.cancelled);
        assert_eq!(cancel_res.granted.len(), 1);
        assert_eq!(cancel_res.granted[0].waiter_id, light_id);
        assert_eq!(pool.available_slots("compute").unwrap(), Some(0));

        // Double release is idempotent
        let lease_light = cancel_res.granted[0].lease_id;
        assert_eq!(pool.release_slot(hold.lease_id), Vec::<SlotLease>::new());
        assert_eq!(pool.release_slot(hold.lease_id), Vec::<SlotLease>::new());
        assert_eq!(pool.release_slot(lease_light), Vec::<SlotLease>::new());
        assert_eq!(pool.total_active_slots(), 0);
    }

    #[test]
    fn batch_submission_and_exact_decimal_ranking() {
        let mut pool = LanePool::new(LanePoolConfig::with_concurrency(1)).unwrap();

        // Submit 3 waiters atomically with subtle IEEE-754 weights
        let batch = pool
            .submit_batch(vec![
                req("default", 1, 0.3, 1, "a-0.3"),
                req("default", 1, 0.300_000_000_000_000_04, 2, "b-ieee"),
                req("default", 1, 0.300_000_000_001, 3, "c-tiny"),
            ])
            .unwrap();

        // Only the highest exact tail wins immediately
        assert_eq!(batch.granted.len(), 1);
        assert_eq!(batch.granted[0].tag.as_deref(), Some("c-tiny"));

        let next = pool.release_slot(batch.granted[0].lease_id);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].tag.as_deref(), Some("b-ieee"));

        let last = pool.release_slot(next[0].lease_id);
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].tag.as_deref(), Some("a-0.3"));

        assert_eq!(pool.release_slot(last[0].lease_id), Vec::<SlotLease>::new());
        assert_eq!(pool.total_active_slots(), 0);
        assert_eq!(pool.total_queued(), 0);
    }

    #[test]
    fn atomic_release_and_submit_lets_higher_priority_successor_win() {
        let mut pool = LanePool::new(LanePoolConfig::with_concurrency(1)).unwrap();
        let SlotRequestOutcome::Granted { lease: first } = pool
            .request_slot(req("default", 1, 5.0, 1, "parent"))
            .unwrap()
        else {
            panic!("expected immediate grant");
        };
        // Low-priority sibling is waiting
        let SlotRequestOutcome::Queued { .. } =
            pool.request_slot(req("default", 1, 1.0, 2, "low")).unwrap()
        else {
            panic!("expected queued");
        };
        // Parent finishes and atomically hands off to a higher-priority child (weight 8)
        let handoff = pool
            .release_and_submit(first.lease_id, vec![req("default", 1, 8.0, 3, "child")])
            .unwrap();
        assert_eq!(handoff.granted.len(), 1);
        assert_eq!(handoff.granted[0].tag.as_deref(), Some("child"));
    }

    #[test]
    fn exact_decimal_wire_rejects_negative_coefficients() {
        let neg = ExactDecimalWire {
            coefficient: "-5".to_owned(),
            places: 1,
        };
        assert_eq!(
            neg.to_exact_decimal().unwrap_err().code(),
            "GRAPH_NON_FINITE_VALUE"
        );

        let zero = ExactDecimalWire {
            coefficient: "0".to_owned(),
            places: 2,
        };
        assert!(zero.to_exact_decimal().is_ok());
    }
}
