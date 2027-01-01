//! Exact-decimal weighted DAG analysis and critical-path priority computation.
//!
//! Uses `num-bigint::BigInt` scaled decimal arithmetic so extreme IEEE-754 weights
//! (e.g. `1e-12`, `1e20`, `0.1 + 0.2` vs `0.3`, `0.30000000000000004`) are summed
//! and compared with zero floating-point rounding drift.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

use indexmap::IndexMap;
use num_bigint::BigInt;
use serde::{Deserialize, Serialize};

use crate::error::{GraphError, GraphResult};

/// Non-negative exact decimal value represented as `coefficient * 10^(-places)`.
#[derive(Debug, Clone, Eq)]
pub struct ExactDecimal {
    /// Non-negative scaled integer coefficient.
    pub coefficient: BigInt,
    /// Number of fractional decimal digits.
    pub places: u32,
}

impl ExactDecimal {
    /// Zero decimal value.
    pub fn zero() -> Self {
        Self {
            coefficient: BigInt::from(0u8),
            places: 0,
        }
    }

    /// Construct from a non-negative finite `f64` using its shortest IEEE-754 decimal expansion.
    pub fn from_f64(value: f64) -> GraphResult<Self> {
        if !value.is_finite() || value < 0.0 {
            return Err(GraphError::NonFiniteValue(format!(
                "weight must be a finite non-negative number (received {value})"
            )));
        }
        if value == 0.0 {
            return Ok(Self::zero());
        }
        let formatted = format!("{value:e}");
        let (mantissa, exp_str) = formatted.split_once('e').ok_or_else(|| {
            GraphError::NonFiniteValue(format!("cannot parse float '{formatted}'"))
        })?;
        let exponent: i32 = exp_str.parse().map_err(|_| {
            GraphError::NonFiniteValue(format!("cannot parse exponent in '{formatted}'"))
        })?;
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        let coefficient = digits.parse::<BigInt>().map_err(|_| {
            GraphError::NonFiniteValue(format!("cannot parse digits in '{formatted}'"))
        })?;
        let frac_len = i32::try_from(fraction.len()).map_err(|_| {
            GraphError::NonFiniteValue(format!("fraction too long in '{formatted}'"))
        })?;
        let signed_places = frac_len - exponent;
        if signed_places < 0 {
            let scale_pow = u32::try_from(-signed_places).map_err(|_| {
                GraphError::NonFiniteValue(format!("exponent out of range in '{formatted}'"))
            })?;
            Ok(Self {
                coefficient: coefficient * pow10(scale_pow),
                places: 0,
            })
        } else {
            let places = u32::try_from(signed_places).map_err(|_| {
                GraphError::NonFiniteValue(format!("decimal places out of range in '{formatted}'"))
            })?;
            Ok(Self {
                coefficient,
                places,
            })
        }
    }

    /// Scale this decimal to `target_places` (must be `>= self.places`).
    pub fn scaled_to(&self, target_places: u32) -> BigInt {
        debug_assert!(target_places >= self.places);
        if target_places == self.places {
            self.coefficient.clone()
        } else {
            &self.coefficient * pow10(target_places - self.places)
        }
    }

    /// Convert back to a finite `f64`.
    pub fn to_f64(&self) -> GraphResult<f64> {
        decimal_to_f64(&self.coefficient, self.places)
    }
}

impl PartialEq for ExactDecimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl PartialOrd for ExactDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExactDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.places == other.places {
            self.coefficient.cmp(&other.coefficient)
        } else {
            let max_places = self.places.max(other.places);
            self.scaled_to(max_places).cmp(&other.scaled_to(max_places))
        }
    }
}

fn pow10(exp: u32) -> BigInt {
    BigInt::from(10u8).pow(exp)
}

fn decimal_to_f64(value: &BigInt, places: u32) -> GraphResult<f64> {
    let text = if places == 0 {
        value.to_string()
    } else {
        let digits = value.to_string();
        let places_usize = places as usize;
        if digits.len() <= places_usize {
            format!("0.{}{digits}", "0".repeat(places_usize - digits.len()))
        } else {
            let split = digits.len() - places_usize;
            format!("{}.{}", &digits[..split], &digits[split..])
        }
    };
    let parsed: f64 = text.parse().map_err(|_| {
        GraphError::NonFiniteValue("DAG aggregate weight exceeds the finite Number range".into())
    })?;
    if !parsed.is_finite() {
        return Err(GraphError::NonFiniteValue(
            "DAG aggregate weight exceeds the finite Number range".into(),
        ));
    }
    Ok(parsed)
}

fn default_weight() -> f64 {
    1.0
}

/// Input node specification for static weighted DAG planning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagNode {
    /// Unique identifier within the DAG.
    pub id: String,
    /// Upstream dependency node IDs.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Scheduling weight (finite, non-negative; defaults to `1.0`).
    #[serde(default = "default_weight")]
    pub weight: f64,
}

impl DagNode {
    /// Create a node with weight `1.0` and no dependencies.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            depends_on: Vec::new(),
            weight: 1.0,
        }
    }

    /// Set upstream dependencies.
    #[must_use]
    pub fn with_depends_on<I, S>(mut self, deps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    /// Set node weight.
    #[must_use]
    pub fn with_weight(mut self, weight: f64) -> Self {
        self.weight = weight;
        self
    }
}

/// Options for [`plan_dag`] and [`analyze_weighted_dag`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagPlanOptions {
    /// Nodes comprising the DAG.
    pub nodes: Vec<DagNode>,
    /// Label included in diagnostic error messages (defaults to `"DAG"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Already-completed node IDs excluded from `ready_order`.
    #[serde(default)]
    pub completed: Vec<String>,
}

/// Critical-path metrics computed for each node in the DAG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagNodeMetrics {
    /// Own node weight.
    pub weight: f64,
    /// Longest weighted path from this node through its descendants (inclusive).
    pub critical_path_tail: f64,
    /// Longest hop count from this node through its descendants (inclusive).
    pub remaining_serial_steps: usize,
    /// Sorted IDs of all transitive downstream dependents.
    pub downstream_ids: Vec<String>,
    /// Count of transitive downstream dependents.
    pub downstream_count: usize,
}

/// Public output of [`plan_dag`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagPlan {
    /// Deterministic lexicographical topological order of all nodes.
    pub topological_order: Vec<String>,
    /// Priority-ranked ready execution order (excluding completed nodes).
    pub ready_order: Vec<String>,
    /// Per-node critical-path metrics keyed by node ID.
    pub nodes: IndexMap<String, DagNodeMetrics>,
    /// Maximum dependency depth (longest hop chain in the graph).
    pub max_dependency_depth: usize,
    /// Maximum number of nodes sharing the same topological level.
    pub max_concurrent_nodes: usize,
    /// `node_count / max_dependency_depth` rounded to 3 decimal places.
    pub effective_parallel_width: f64,
    /// `(max_dependency_depth - 1) / (node_count - 1)` clamped to `[0, 1]` and rounded to 3 decimal places.
    pub serialization_ratio: f64,
}

/// Full exact analysis including scaled integer tails and weights.
#[derive(Debug, Clone)]
pub struct ExactDagAnalysis {
    /// Public DAG plan.
    pub plan: DagPlan,
    /// Common decimal scale shared by `exact_tails` and `exact_weights`.
    pub decimal_places: u32,
    /// Exact scaled critical-path tail for each node ID.
    pub exact_tails: IndexMap<String, BigInt>,
    /// Exact scaled own weight for each node ID.
    pub exact_weights: IndexMap<String, BigInt>,
}

impl ExactDagAnalysis {
    /// Return the exact critical-path tail as an [`ExactDecimal`].
    pub fn exact_tail_decimal(&self, id: &str) -> Option<ExactDecimal> {
        self.exact_tails.get(id).map(|coeff| ExactDecimal {
            coefficient: coeff.clone(),
            places: self.decimal_places,
        })
    }

    /// Return the exact own weight as an [`ExactDecimal`].
    pub fn exact_weight_decimal(&self, id: &str) -> Option<ExactDecimal> {
        self.exact_weights.get(id).map(|coeff| ExactDecimal {
            coefficient: coeff.clone(),
            places: self.decimal_places,
        })
    }
}

/// Compute exact critical-path metrics and topological / priority-ready orders
/// for a weighted DAG.
#[tracing::instrument(skip_all, fields(node_count = options.nodes.len(), skip_ready_order))]
pub fn analyze_weighted_dag(
    options: &DagPlanOptions,
    skip_ready_order: bool,
) -> GraphResult<ExactDagAnalysis> {
    let label = options.label.as_deref().unwrap_or("DAG");
    let completed: HashSet<&str> = options.completed.iter().map(String::as_str).collect();

    let mut by_id: IndexMap<&str, &DagNode> = IndexMap::with_capacity(options.nodes.len());
    let mut parts: IndexMap<&str, ExactDecimal> = IndexMap::with_capacity(options.nodes.len());
    let mut decimal_places: u32 = 0;

    for node in &options.nodes {
        if by_id.contains_key(node.id.as_str()) {
            return Err(GraphError::DuplicateNode(format!(
                "{label}: duplicate node \"{}\"",
                node.id
            )));
        }
        if !node.weight.is_finite() || node.weight < 0.0 {
            return Err(GraphError::NonFiniteValue(format!(
                "{label} node \"{}\" weight must be a finite non-negative number",
                node.id
            )));
        }
        let part = ExactDecimal::from_f64(node.weight)?;
        decimal_places = decimal_places.max(part.places);
        parts.insert(node.id.as_str(), part);
        by_id.insert(node.id.as_str(), node);
    }

    let mut exact_weights: IndexMap<String, BigInt> = IndexMap::with_capacity(by_id.len());
    for (id, part) in &parts {
        exact_weights.insert((*id).to_owned(), part.scaled_to(decimal_places));
    }

    let (dependencies, children) = build_adjacency(&options.nodes, &by_id, label)?;
    let topo = topological_sort(&by_id, &dependencies, &children, &HashSet::new(), label)?;

    let index_by_id: HashMap<&str, usize> = topo
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.as_str(), idx))
        .collect();

    let (max_dependency_depth, max_concurrent_nodes) = compute_level_stats(&topo, &dependencies);

    let mut tails: IndexMap<String, BigInt> = IndexMap::with_capacity(topo.len());
    let mut serial_steps: HashMap<&str, usize> = HashMap::with_capacity(topo.len());
    let mut descendants: HashMap<&str, BigInt> = HashMap::with_capacity(topo.len());

    compute_backward_metrics(
        &topo,
        &children,
        &index_by_id,
        &exact_weights,
        &mut tails,
        &mut serial_steps,
        &mut descendants,
    );

    let metrics = build_node_metrics(
        &topo,
        &by_id,
        &tails,
        &serial_steps,
        &descendants,
        decimal_places,
    )?;

    let ready_order = if skip_ready_order {
        Vec::new()
    } else {
        compute_ready_order(
            &by_id,
            &dependencies,
            &children,
            &completed,
            &tails,
            &exact_weights,
            &metrics,
            label,
        )?
    };

    #[allow(clippy::cast_precision_loss)]
    let node_count_f = by_id.len() as f64;
    #[allow(clippy::cast_precision_loss)]
    let depth_f = max_dependency_depth as f64;
    let raw_width = if max_dependency_depth > 0 {
        node_count_f / depth_f
    } else {
        0.0
    };
    let raw_serialization = if by_id.len() > 1 {
        (depth_f - 1.0) / (node_count_f - 1.0)
    } else {
        0.0
    };

    let effective_parallel_width = round_3dp(raw_width);
    let serialization_ratio = round_3dp(raw_serialization).clamp(0.0, 1.0);

    Ok(ExactDagAnalysis {
        plan: DagPlan {
            topological_order: topo,
            ready_order,
            nodes: metrics,
            max_dependency_depth,
            max_concurrent_nodes,
            effective_parallel_width,
            serialization_ratio,
        },
        decimal_places,
        exact_tails: tails,
        exact_weights,
    })
}

/// Pure static weighted DAG planner.
pub fn plan_dag(options: &DagPlanOptions) -> GraphResult<DagPlan> {
    analyze_weighted_dag(options, false).map(|analysis| analysis.plan)
}

fn round_3dp(value: f64) -> f64 {
    (value * 1000.0 + 0.5).floor() / 1000.0
}

type AdjacencyMaps<'a> = (
    HashMap<&'a str, Vec<&'a str>>,
    HashMap<&'a str, Vec<&'a str>>,
);

fn build_adjacency<'a>(
    nodes: &'a [DagNode],
    by_id: &IndexMap<&'a str, &'a DagNode>,
    label: &str,
) -> GraphResult<AdjacencyMaps<'a>> {
    let mut dependencies: HashMap<&'a str, Vec<&'a str>> = HashMap::with_capacity(by_id.len());
    let mut children: HashMap<&'a str, Vec<&'a str>> =
        by_id.keys().map(|&id| (id, Vec::new())).collect();

    for node in nodes {
        let mut deps: Vec<&'a str> = node.depends_on.iter().map(String::as_str).collect();
        deps.sort_unstable();
        deps.dedup();
        for &dep in &deps {
            if !by_id.contains_key(dep) {
                return Err(GraphError::UnknownDependency(format!(
                    "{label}: node \"{}\" depends on unknown node \"{dep}\"",
                    node.id
                )));
            }
            children
                .get_mut(dep)
                .expect("validated dependency key exists")
                .push(node.id.as_str());
        }
        dependencies.insert(node.id.as_str(), deps);
    }
    for child_ids in children.values_mut() {
        child_ids.sort_unstable();
    }
    Ok((dependencies, children))
}

fn compute_level_stats(topo: &[String], dependencies: &HashMap<&str, Vec<&str>>) -> (usize, usize) {
    let mut levels: HashMap<&str, usize> = HashMap::with_capacity(topo.len());
    let mut level_counts: HashMap<usize, usize> = HashMap::new();
    let mut max_dependency_depth: usize = 0;
    let mut max_concurrent_nodes: usize = 0;

    for id in topo {
        let mut level = 0usize;
        if let Some(deps) = dependencies.get(id.as_str()) {
            for &dep in deps {
                level = level.max(levels.get(dep).copied().unwrap_or(0) + 1);
            }
        }
        levels.insert(id.as_str(), level);
        let count = level_counts.entry(level).or_insert(0);
        *count += 1;
        max_dependency_depth = max_dependency_depth.max(level + 1);
        max_concurrent_nodes = max_concurrent_nodes.max(*count);
    }
    (max_dependency_depth, max_concurrent_nodes)
}

fn compute_backward_metrics<'a>(
    topo: &'a [String],
    children: &HashMap<&str, Vec<&str>>,
    index_by_id: &HashMap<&str, usize>,
    exact_weights: &IndexMap<String, BigInt>,
    tails: &mut IndexMap<String, BigInt>,
    serial_steps: &mut HashMap<&'a str, usize>,
    descendants: &mut HashMap<&'a str, BigInt>,
) {
    for id in topo.iter().rev() {
        let id_str = id.as_str();
        let mut best_tail = BigInt::from(0u8);
        let mut best_serial = 0usize;
        let mut reach = BigInt::from(0u8);
        if let Some(child_ids) = children.get(id_str) {
            for &child in child_ids {
                if let Some(child_tail) = tails.get(child)
                    && child_tail > &best_tail
                {
                    best_tail.clone_from(child_tail);
                }
                if let Some(&child_serial) = serial_steps.get(child) {
                    best_serial = best_serial.max(child_serial);
                }
                let child_idx = index_by_id[child];
                reach |= BigInt::from(1u8) << child_idx;
                if let Some(child_reach) = descendants.get(child) {
                    reach |= child_reach;
                }
            }
        }
        let own_exact = &exact_weights[id_str];
        tails.insert(id.clone(), own_exact + best_tail);
        serial_steps.insert(id_str, 1 + best_serial);
        descendants.insert(id_str, reach);
    }
}

fn build_node_metrics(
    topo: &[String],
    by_id: &IndexMap<&str, &DagNode>,
    tails: &IndexMap<String, BigInt>,
    serial_steps: &HashMap<&str, usize>,
    descendants: &HashMap<&str, BigInt>,
    decimal_places: u32,
) -> GraphResult<IndexMap<String, DagNodeMetrics>> {
    let mut metrics: IndexMap<String, DagNodeMetrics> = IndexMap::with_capacity(topo.len());
    for id in topo {
        let id_str = id.as_str();
        let reach = &descendants[id_str];
        let mut downstream_ids = Vec::new();
        for (idx, candidate) in topo.iter().enumerate() {
            if reach.bit(idx as u64) {
                downstream_ids.push(candidate.clone());
            }
        }
        downstream_ids.sort();
        let downstream_count = downstream_ids.len();
        let critical_path_tail = decimal_to_f64(&tails[id_str], decimal_places)?;
        metrics.insert(
            id.clone(),
            DagNodeMetrics {
                weight: by_id[id_str].weight,
                critical_path_tail,
                remaining_serial_steps: serial_steps[id_str],
                downstream_ids,
                downstream_count,
            },
        );
    }
    Ok(metrics)
}

#[allow(clippy::too_many_arguments)]
fn compute_ready_order(
    by_id: &IndexMap<&str, &DagNode>,
    dependencies: &HashMap<&str, Vec<&str>>,
    children: &HashMap<&str, Vec<&str>>,
    completed: &HashSet<&str>,
    tails: &IndexMap<String, BigInt>,
    exact_weights: &IndexMap<String, BigInt>,
    metrics: &IndexMap<String, DagNodeMetrics>,
    label: &str,
) -> GraphResult<Vec<String>> {
    let ready_topo = topological_sort(by_id, dependencies, children, completed, label)?;
    let mut ready_degrees: HashMap<&str, usize> = HashMap::with_capacity(ready_topo.len());
    for id in &ready_topo {
        let deg = dependencies.get(id.as_str()).map_or(0, |deps| {
            deps.iter().filter(|d| !completed.contains(*d)).count()
        });
        ready_degrees.insert(id.as_str(), deg);
    }

    let mut heap: BinaryHeap<ReadyEntry<'_>> = BinaryHeap::new();
    for id in &ready_topo {
        if ready_degrees[id.as_str()] == 0 {
            heap.push(ReadyEntry {
                id: id.as_str(),
                tail: &tails[id.as_str()],
                serial_steps: metrics[id.as_str()].remaining_serial_steps,
                downstream_count: metrics[id.as_str()].downstream_count,
                weight: &exact_weights[id.as_str()],
            });
        }
    }

    let mut ready_order = Vec::with_capacity(ready_topo.len());
    while let Some(entry) = heap.pop() {
        ready_order.push(entry.id.to_owned());
        if let Some(child_ids) = children.get(entry.id) {
            for &child in child_ids {
                if let Some(deg) = ready_degrees.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        heap.push(ReadyEntry {
                            id: child,
                            tail: &tails[child],
                            serial_steps: metrics[child].remaining_serial_steps,
                            downstream_count: metrics[child].downstream_count,
                            weight: &exact_weights[child],
                        });
                    }
                }
            }
        }
    }
    Ok(ready_order)
}

fn topological_sort(
    by_id: &IndexMap<&str, &DagNode>,
    dependencies: &HashMap<&str, Vec<&str>>,
    children: &HashMap<&str, Vec<&str>>,
    ignored: &HashSet<&str>,
    label: &str,
) -> GraphResult<Vec<String>> {
    let mut degrees: HashMap<&str, usize> = HashMap::new();
    for &id in by_id.keys() {
        if ignored.contains(id) {
            continue;
        }
        let deg = dependencies.get(id).map_or(0, |deps| {
            deps.iter().filter(|d| !ignored.contains(*d)).count()
        });
        degrees.insert(id, deg);
    }

    let mut ready: BTreeSet<&str> = degrees
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();

    let mut order = Vec::with_capacity(degrees.len());
    while let Some(id) = ready.pop_first() {
        order.push(id.to_owned());
        if let Some(child_ids) = children.get(id) {
            for &child in child_ids {
                if let Some(deg) = degrees.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(child);
                    }
                }
            }
        }
    }

    if order.len() != degrees.len() {
        let mut cycle: Vec<&str> = degrees
            .iter()
            .filter_map(|(&id, &deg)| (deg > 0).then_some(id))
            .collect();
        cycle.sort_unstable();
        return Err(GraphError::Cycle(format!(
            "{label} contains a dependency cycle involving: {}",
            cycle.join(", ")
        )));
    }

    Ok(order)
}

#[derive(Eq, PartialEq)]
struct ReadyEntry<'a> {
    id: &'a str,
    tail: &'a BigInt,
    serial_steps: usize,
    downstream_count: usize,
    weight: &'a BigInt,
}

impl Ord for ReadyEntry<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.tail
            .cmp(other.tail)
            .then_with(|| self.serial_steps.cmp(&other.serial_steps))
            .then_with(|| self.downstream_count.cmp(&other.downstream_count))
            .then_with(|| self.weight.cmp(other.weight))
            .then_with(|| Reverse(self.id).cmp(&Reverse(other.id)))
    }
}

impl PartialOrd for ReadyEntry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde::Deserialize;

    use super::*;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenFixture {
        cases: Vec<GoldenCase>,
        error_cases: Vec<GoldenErrorCase>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenCase {
        id: String,
        input: DagPlanOptions,
        expected: GoldenExpected,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenExpected {
        topological_order: Vec<String>,
        ready_order: Vec<String>,
        max_dependency_depth: usize,
        max_concurrent_nodes: usize,
        effective_parallel_width: f64,
        serialization_ratio: f64,
        nodes: IndexMap<String, GoldenNodeMetrics>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenNodeMetrics {
        weight: f64,
        critical_path_tail: f64,
        remaining_serial_steps: usize,
        downstream_ids: Vec<String>,
        downstream_count: usize,
        exact_tail: String,
        exact_weight: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenErrorCase {
        id: String,
        input: DagPlanOptions,
        expected_error: GoldenExpectedError,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenExpectedError {
        name: String,
        message: String,
    }

    fn load_golden_fixture() -> GoldenFixture {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/golden/graph/plan-dag.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", fixture_path.display()));
        serde_json::from_str(&raw).expect("valid golden JSON")
    }

    fn assert_case_matches(case: &GoldenCase) {
        let analysis = analyze_weighted_dag(&case.input, false)
            .unwrap_or_else(|e| panic!("case '{}' failed unexpectedly: {e}", case.id));
        let plan = &analysis.plan;

        assert_eq!(plan.topological_order, case.expected.topological_order);
        assert_eq!(plan.ready_order, case.expected.ready_order);
        assert_eq!(
            plan.max_dependency_depth,
            case.expected.max_dependency_depth
        );
        assert_eq!(
            plan.max_concurrent_nodes,
            case.expected.max_concurrent_nodes
        );
        assert!(
            (plan.effective_parallel_width - case.expected.effective_parallel_width).abs() < 1e-12
        );
        assert!((plan.serialization_ratio - case.expected.serialization_ratio).abs() < 1e-12);
        assert_eq!(plan.nodes.len(), case.expected.nodes.len());

        for (node_id, exp) in &case.expected.nodes {
            let actual = plan
                .nodes
                .get(node_id)
                .unwrap_or_else(|| panic!("case '{}' missing node '{node_id}'", case.id));
            assert_eq!(actual.weight.to_bits(), exp.weight.to_bits());
            assert_eq!(
                actual.critical_path_tail.to_bits(),
                exp.critical_path_tail.to_bits()
            );
            assert_eq!(actual.remaining_serial_steps, exp.remaining_serial_steps);
            assert_eq!(actual.downstream_ids, exp.downstream_ids);
            assert_eq!(actual.downstream_count, exp.downstream_count);
            assert_eq!(analysis.exact_tails[node_id].to_string(), exp.exact_tail);
            assert_eq!(
                analysis.exact_weights[node_id].to_string(),
                exp.exact_weight
            );
        }
    }

    #[test]
    fn golden_plan_dag_cases_exact_parity() {
        let fixture = load_golden_fixture();
        assert_eq!(fixture.cases.len(), 9);
        for case in &fixture.cases {
            assert_case_matches(case);
        }
    }

    #[test]
    fn golden_plan_dag_error_cases_parity() {
        let fixture = load_golden_fixture();
        assert_eq!(fixture.error_cases.len(), 4);
        for err_case in &fixture.error_cases {
            let err = plan_dag(&err_case.input)
                .expect_err(&format!("error case '{}' should fail", err_case.id));
            assert_eq!(err.to_string(), err_case.expected_error.message);
            match err_case.expected_error.name.as_str() {
                "GraphCycleError" => assert_eq!(err.code(), "GRAPH_CYCLE"),
                "RangeError" => assert_eq!(err.code(), "GRAPH_NON_FINITE_VALUE"),
                _ => assert!(matches!(
                    err.code(),
                    "GRAPH_DUPLICATE_NODE" | "GRAPH_UNKNOWN_DEPENDENCY"
                )),
            }
        }
    }

    #[test]
    fn exact_decimal_rejects_nan_infinity_and_negative() {
        assert_eq!(
            ExactDecimal::from_f64(f64::NAN).unwrap_err().code(),
            "GRAPH_NON_FINITE_VALUE"
        );
        assert_eq!(
            ExactDecimal::from_f64(f64::INFINITY).unwrap_err().code(),
            "GRAPH_NON_FINITE_VALUE"
        );
        assert_eq!(
            ExactDecimal::from_f64(-0.1).unwrap_err().code(),
            "GRAPH_NON_FINITE_VALUE"
        );
        assert_eq!(ExactDecimal::from_f64(0.0).unwrap(), ExactDecimal::zero());
    }

    #[test]
    fn exact_decimal_cross_scale_ordering() {
        let a = ExactDecimal::from_f64(0.3).unwrap();
        let b = ExactDecimal::from_f64(0.300_000_000_000_000_04).unwrap();
        assert!(b > a);
        let c = ExactDecimal::from_f64(1e20).unwrap();
        assert!(c > b);
    }
}
