//! Versioned graph checkpoints, path-segment validation, structural compatibility
//! verification, finite JSON validation, and prefix-tree invalidation.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{GraphError, GraphResult};
use crate::types::{GraphDefinition, GraphRunStatus, LoopBodyDef, NodeDef, NodeStatus};

/// Current checkpoint schema version.
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// Validate that a graph ID, node ID, or control-flow path segment is safe for
/// slash-delimited execution paths and prefix-tree checkpoints.
pub fn is_valid_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value != "__proto__"
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
}

/// Assert that `value` is a valid path segment, returning `GRAPH_INVALID_SEGMENT` otherwise.
pub fn assert_valid_segment(value: &str, context: &str) -> GraphResult<()> {
    if !is_valid_segment(value) {
        return Err(GraphError::InvalidSegment(format!(
            "Invalid graph path segment '{value}' ({context})"
        )));
    }
    Ok(())
}

/// Recursively validate that a [`serde_json::Value`] contains only finite JSON numbers
/// (no out-of-range numbers that fail IEEE-754 finite representation).
pub fn validate_finite_json(value: &Value, context: &str) -> GraphResult<()> {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
        Value::Number(num) => {
            if num.is_i64() || num.is_u64() {
                return Ok(());
            }
            match num.as_f64() {
                Some(f) if f.is_finite() => Ok(()),
                _ => Err(GraphError::NonFiniteValue(format!(
                    "{context}: JSON number is not finite"
                ))),
            }
        }
        Value::Array(items) => {
            for item in items {
                validate_finite_json(item, context)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, v) in map {
                if k == "__proto__" {
                    return Err(GraphError::InvalidSegment(format!(
                        "{context}: '__proto__' key is disallowed in checkpoint JSON"
                    )));
                }
                validate_finite_json(v, context)?;
            }
            Ok(())
        }
    }
}

/// Engine-owned control-flow decision recorded in [`GraphCheckpoint::decisions`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CheckpointDecision {
    /// Selected branch case key (`None` when the branch returned `undefined` / skipped).
    Branch {
        /// Selected case name, or `None` if skipped.
        #[serde(rename = "case")]
        selected_case: Option<String>,
    },
    /// Completed loop iteration progress and whether `until` still needs evaluation.
    Loop {
        /// Number of fully completed iterations.
        completed_iterations: u32,
        /// `true` if the last iteration finished its body but `until` has not yet been committed.
        #[serde(default)]
        needs_until_check: bool,
        /// Optional JSON-serialized per-iteration output summaries.
        #[serde(default)]
        iteration_outputs: Vec<Value>,
    },
}

/// Versioned (`schema_version = 1`) checkpoint snapshot cleanly separating
/// engine-owned state (`node_states`, `decisions`, `manifests`) from opaque
/// user payloads (`outputs`, `metadata`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphCheckpoint {
    /// Checkpoint schema version (must equal [`CHECKPOINT_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Graph identifier that produced this checkpoint.
    pub graph_id: String,
    /// Run status at the time the snapshot was captured.
    pub status: GraphRunStatus,
    /// ISO-8601 timestamp when the run originally started.
    pub started_at: String,
    /// ISO-8601 timestamp when this checkpoint was last updated.
    pub updated_at: String,
    /// Engine-owned per-execution-path node statuses.
    #[serde(default)]
    pub node_states: IndexMap<String, NodeStatus>,
    /// Engine-owned branch and loop control decisions.
    #[serde(default)]
    pub decisions: IndexMap<String, CheckpointDecision>,
    /// Engine-owned `expand.discover` JSON manifests.
    #[serde(default)]
    pub manifests: IndexMap<String, Value>,
    /// Opaque JSON-serializable user outputs keyed by execution path.
    #[serde(default)]
    pub outputs: IndexMap<String, Value>,
    /// Opaque consumer-owned checkpoint metadata.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub metadata: IndexMap<String, Value>,
    /// Optional terminal error message if `status` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl GraphCheckpoint {
    /// Create a fresh v1 checkpoint for a newly started graph run.
    pub fn new(
        graph_id: impl Into<String>,
        started_at: impl Into<String>,
        updated_at: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            graph_id: graph_id.into(),
            status: GraphRunStatus::Running,
            started_at: started_at.into(),
            updated_at: updated_at.into(),
            node_states: IndexMap::new(),
            decisions: IndexMap::new(),
            manifests: IndexMap::new(),
            outputs: IndexMap::new(),
            metadata: IndexMap::new(),
            error: None,
        }
    }
}

/// Upfront structural compatibility check executed before resuming a graph from
/// a [`GraphCheckpoint`]. Returns `GRAPH_CHECKPOINT_MISMATCH` on any schema,
/// graph ID, node kind, branch case, loop bound, or manifest incompatibility.
#[tracing::instrument(skip_all, fields(graph_id = %def.id, checkpoint_graph_id = %checkpoint.graph_id))]
pub fn validate_checkpoint_compatibility(
    def: &GraphDefinition,
    checkpoint: &GraphCheckpoint,
) -> GraphResult<()> {
    if checkpoint.schema_version != CHECKPOINT_SCHEMA_VERSION {
        return Err(GraphError::CheckpointMismatch(format!(
            "Unsupported checkpoint schemaVersion {} (expected {CHECKPOINT_SCHEMA_VERSION})",
            checkpoint.schema_version
        )));
    }
    if checkpoint.graph_id != def.id {
        return Err(GraphError::CheckpointMismatch(format!(
            "Checkpoint graphId '{}' does not match '{}'",
            checkpoint.graph_id, def.id
        )));
    }

    for path in checkpoint.node_states.keys() {
        validate_path_against_definition(def, path, "nodeStates")?;
    }
    for (path, output) in &checkpoint.outputs {
        validate_path_against_definition(def, path, "outputs")?;
        validate_finite_json(output, &format!("checkpoint.outputs['{path}']"))?;
    }
    for (key, value) in &checkpoint.metadata {
        validate_finite_json(value, &format!("checkpoint.metadata['{key}']"))?;
    }
    for (path, decision) in &checkpoint.decisions {
        let resolved = validate_path_against_definition(def, path, "decisions")?;
        validate_decision_against_node(path, decision, resolved)?;
    }
    for (path, manifest) in &checkpoint.manifests {
        let resolved = validate_path_against_definition(def, path, "manifests")?;
        validate_finite_json(manifest, &format!("checkpoint.manifests['{path}']"))?;
        if let Some(node) = resolved {
            match node {
                NodeDef::Expand(exp) if exp.has_discover => {}
                NodeDef::Expand(_) => {
                    return Err(GraphError::CheckpointMismatch(format!(
                        "Checkpoint manifest at '{path}' targets expand node '{}' without discover()",
                        node.id()
                    )));
                }
                other => {
                    return Err(GraphError::CheckpointMismatch(format!(
                        "Checkpoint manifest at '{path}' targets {:?} node '{}' instead of expand",
                        other.kind(),
                        other.id()
                    )));
                }
            }
        }
    }

    Ok(())
}

fn validate_path_against_definition<'a>(
    def: &'a GraphDefinition,
    path: &str,
    section: &str,
) -> GraphResult<Option<&'a NodeDef>> {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() < 2 {
        return Err(GraphError::CheckpointMismatch(format!(
            "Checkpoint {section} path '{path}' must contain at least '<graphId>/<nodeId>'"
        )));
    }
    for seg in &segments {
        if !is_valid_segment(seg) {
            return Err(GraphError::CheckpointMismatch(format!(
                "Checkpoint {section} path '{path}' contains invalid segment '{seg}'"
            )));
        }
    }
    if segments[0] != def.id {
        return Err(GraphError::CheckpointMismatch(format!(
            "Checkpoint {section} path '{path}' does not belong to graph '{}'",
            def.id
        )));
    }

    // Walk statically known structure from root nodes down the path.
    let mut current_nodes: &[NodeDef] = &def.nodes;
    let mut idx = 1usize;
    while idx < segments.len() {
        let node_id = segments[idx];
        let Some(node) = current_nodes.iter().find(|n| n.id() == node_id) else {
            return Err(GraphError::CheckpointMismatch(format!(
                "Checkpoint {section} path '{path}' references unknown node '{node_id}'"
            )));
        };
        idx += 1;
        if idx == segments.len() {
            return Ok(Some(node));
        }

        // Remaining segments descend inside `node`:
        let next_seg = segments[idx];
        if next_seg == "catch" {
            if !node.has_catch() {
                return Err(GraphError::CheckpointMismatch(format!(
                    "Checkpoint {section} path '{path}' references catch subgraph on node '{}' without catch",
                    node.id()
                )));
            }
            // Catch subgraphs are dynamically generated at runtime.
            return Ok(None);
        }

        match node {
            NodeDef::Task(_) => {
                return Err(GraphError::CheckpointMismatch(format!(
                    "Checkpoint {section} path '{path}' descends below leaf task '{}'",
                    node.id()
                )));
            }
            NodeDef::Branch(b) => {
                let Some(case_nodes) = b.cases.get(next_seg) else {
                    return Err(GraphError::CheckpointMismatch(format!(
                        "Checkpoint {section} path '{path}' references unknown branch case '{next_seg}' on '{}'",
                        b.id
                    )));
                };
                idx += 1;
                if idx == segments.len() {
                    return Ok(None);
                }
                current_nodes = case_nodes;
            }
            NodeDef::Loop(l) => {
                let Some(iter_str) = next_seg.strip_prefix("iter-") else {
                    return Err(GraphError::CheckpointMismatch(format!(
                        "Checkpoint {section} path '{path}' has invalid loop iteration segment '{next_seg}' on '{}'",
                        l.id
                    )));
                };
                let iter_num: u32 = iter_str.parse().map_err(|_| {
                    GraphError::CheckpointMismatch(format!(
                        "Checkpoint {section} path '{path}' has non-numeric loop iteration '{next_seg}' on '{}'",
                        l.id
                    ))
                })?;
                if iter_num == 0 || iter_num > l.max_iterations {
                    return Err(GraphError::CheckpointMismatch(format!(
                        "Checkpoint {section} path '{path}' iteration {iter_num} exceeds loop '{}' maxIterations ({})",
                        l.id, l.max_iterations
                    )));
                }
                idx += 1;
                if idx == segments.len() {
                    return Ok(None);
                }
                match &l.body {
                    LoopBodyDef::Static { nodes } => current_nodes = nodes,
                    LoopBodyDef::Dynamic => return Ok(None),
                }
            }
            NodeDef::Expand(_) => {
                // Children of `expand` are dynamically built at runtime.
                return Ok(None);
            }
        }
    }

    Ok(None)
}

fn validate_decision_against_node(
    path: &str,
    decision: &CheckpointDecision,
    resolved: Option<&NodeDef>,
) -> GraphResult<()> {
    let Some(node) = resolved else {
        return Ok(());
    };
    match (decision, node) {
        (CheckpointDecision::Branch { selected_case }, NodeDef::Branch(b)) => {
            if let Some(case_name) = selected_case
                && (!is_valid_segment(case_name) || !b.cases.contains_key(case_name))
            {
                return Err(GraphError::CheckpointMismatch(format!(
                    "Checkpoint branch decision at '{path}' selects unknown case '{case_name}'"
                )));
            }
            Ok(())
        }
        (
            CheckpointDecision::Loop {
                completed_iterations,
                ..
            },
            NodeDef::Loop(l),
        ) => {
            if *completed_iterations > l.max_iterations {
                return Err(GraphError::CheckpointMismatch(format!(
                    "Checkpoint loop decision at '{path}' has completedIterations={completed_iterations} > maxIterations={}",
                    l.max_iterations
                )));
            }
            Ok(())
        }
        (CheckpointDecision::Branch { .. }, other) => Err(GraphError::CheckpointMismatch(format!(
            "Checkpoint branch decision at '{path}' targets {:?} node '{}'",
            other.kind(),
            other.id()
        ))),
        (CheckpointDecision::Loop { .. }, other) => Err(GraphError::CheckpointMismatch(format!(
            "Checkpoint loop decision at '{path}' targets {:?} node '{}'",
            other.kind(),
            other.id()
        ))),
    }
}

/// Options controlling [`invalidate_checkpoint`] behavior.
#[derive(Debug, Clone, Default)]
pub struct InvalidateCheckpointOptions {
    /// Always reset `status` to `Running` and clear `error` even when no entries matched.
    pub force_reset_status: bool,
    /// Replacement ISO-8601 `updated_at` timestamp applied when the checkpoint is modified.
    pub updated_at: Option<String>,
}

/// Prune any node states, outputs, decisions, and manifests whose execution path
/// contains a segment matching `should_invalidate_segment` (and all descendants),
/// plus optional metadata keys matching `should_invalidate_metadata_key`.
#[tracing::instrument(skip_all, fields(graph_id = %snapshot.graph_id))]
pub fn invalidate_checkpoint<FS, FM>(
    snapshot: &GraphCheckpoint,
    mut should_invalidate_segment: FS,
    mut should_invalidate_metadata_key: Option<FM>,
    options: &InvalidateCheckpointOptions,
) -> GraphCheckpoint
where
    FS: FnMut(&str) -> bool,
    FM: FnMut(&str) -> bool,
{
    let mut matches_path = |path: &str| path.split('/').any(&mut should_invalidate_segment);

    let mut node_states = IndexMap::new();
    for (path, status) in &snapshot.node_states {
        if !matches_path(path) {
            node_states.insert(path.clone(), *status);
        }
    }

    let mut outputs = IndexMap::new();
    for (path, value) in &snapshot.outputs {
        if !matches_path(path) {
            outputs.insert(path.clone(), value.clone());
        }
    }

    let mut decisions = IndexMap::new();
    for (path, value) in &snapshot.decisions {
        if !matches_path(path) {
            decisions.insert(path.clone(), value.clone());
        }
    }

    let mut manifests = IndexMap::new();
    for (path, value) in &snapshot.manifests {
        if !matches_path(path) {
            manifests.insert(path.clone(), value.clone());
        }
    }

    let mut metadata = IndexMap::new();
    let mut metadata_changed = false;
    for (key, value) in &snapshot.metadata {
        let drop_key = should_invalidate_metadata_key
            .as_mut()
            .is_some_and(|pred| pred(key));
        if drop_key {
            metadata_changed = true;
        } else {
            metadata.insert(key.clone(), value.clone());
        }
    }

    let changed = options.force_reset_status
        || node_states.len() != snapshot.node_states.len()
        || outputs.len() != snapshot.outputs.len()
        || decisions.len() != snapshot.decisions.len()
        || manifests.len() != snapshot.manifests.len()
        || metadata_changed;

    GraphCheckpoint {
        schema_version: snapshot.schema_version,
        graph_id: snapshot.graph_id.clone(),
        status: if changed {
            GraphRunStatus::Running
        } else {
            snapshot.status
        },
        started_at: snapshot.started_at.clone(),
        updated_at: if changed {
            options
                .updated_at
                .clone()
                .unwrap_or_else(|| snapshot.updated_at.clone())
        } else {
            snapshot.updated_at.clone()
        },
        node_states,
        decisions,
        manifests,
        outputs,
        metadata,
        error: if changed {
            None
        } else {
            snapshot.error.clone()
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde::Deserialize;
    use serde_json::json;

    use super::*;
    use crate::types::{BranchNodeDef, ExpandNodeDef, LoopNodeDef, RunCondition, TaskNodeDef};

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoldenCheckpointFixture {
        valid_segments: Vec<SegmentCase>,
        completed_workflow_snapshot: LegacySnapshot,
        invalidation_cases: Vec<InvalidationCase>,
    }

    #[derive(Deserialize)]
    struct SegmentCase {
        segment: String,
        valid: bool,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacySnapshot {
        graph_id: String,
        status: GraphRunStatus,
        started_at: String,
        updated_at: String,
        outputs: IndexMap<String, Value>,
        decisions: IndexMap<String, Value>,
        #[serde(default)]
        metadata: IndexMap<String, Value>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct InvalidationCase {
        id: String,
        target_segment: String,
        #[serde(default)]
        invalidate_metadata_key: Option<String>,
        expected: ExpectedInvalidation,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ExpectedInvalidation {
        status: GraphRunStatus,
        outputs: IndexMap<String, Value>,
        decisions: IndexMap<String, Value>,
        #[serde(default)]
        metadata: IndexMap<String, Value>,
        updated_at_changed: bool,
    }

    fn load_fixture() -> GoldenCheckpointFixture {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/golden/graph/checkpoints.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        serde_json::from_str(&raw).expect("valid golden checkpoints JSON")
    }

    fn to_v1_checkpoint(legacy: &LegacySnapshot) -> GraphCheckpoint {
        let mut decisions = IndexMap::new();
        let mut manifests = IndexMap::new();
        for (path, val) in &legacy.decisions {
            if let Some(case) = val.get("case") {
                decisions.insert(
                    path.clone(),
                    CheckpointDecision::Branch {
                        selected_case: case.as_str().map(str::to_owned),
                    },
                );
            } else if let Some(manifest) = val.get("manifest") {
                manifests.insert(path.clone(), manifest.clone());
            } else if let Some(completed) = val.get("completedIterations").and_then(Value::as_u64) {
                decisions.insert(
                    path.clone(),
                    CheckpointDecision::Loop {
                        completed_iterations: u32::try_from(completed).unwrap(),
                        needs_until_check: val
                            .get("needsUntilCheck")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        iteration_outputs: val
                            .get("outputs")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default(),
                    },
                );
            }
        }
        let node_states = legacy
            .outputs
            .keys()
            .map(|p| (p.clone(), NodeStatus::Completed))
            .collect();
        GraphCheckpoint {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            graph_id: legacy.graph_id.clone(),
            status: legacy.status,
            started_at: legacy.started_at.clone(),
            updated_at: legacy.updated_at.clone(),
            node_states,
            decisions,
            manifests,
            outputs: legacy.outputs.clone(),
            metadata: legacy.metadata.clone(),
            error: None,
        }
    }

    #[test]
    fn golden_valid_segments_exact_parity() {
        let fixture = load_fixture();
        for case in &fixture.valid_segments {
            assert_eq!(
                is_valid_segment(&case.segment),
                case.valid,
                "segment {:?} mismatch",
                case.segment
            );
        }
    }

    #[test]
    fn golden_invalidation_cases_parity() {
        let fixture = load_fixture();
        let snap = to_v1_checkpoint(&fixture.completed_workflow_snapshot);

        for case in &fixture.invalidation_cases {
            let new_ts = "2026-01-01T00:00:10.000Z";
            let pruned = invalidate_checkpoint(
                &snap,
                |seg| seg == case.target_segment,
                case.invalidate_metadata_key
                    .as_deref()
                    .map(|target_key| move |k: &str| k == target_key),
                &InvalidateCheckpointOptions {
                    force_reset_status: false,
                    updated_at: Some(new_ts.to_owned()),
                },
            );

            assert_eq!(pruned.status, case.expected.status, "case '{}'", case.id);
            assert_eq!(pruned.outputs, case.expected.outputs, "case '{}'", case.id);
            assert_eq!(
                pruned.metadata, case.expected.metadata,
                "case '{}'",
                case.id
            );
            assert_eq!(
                pruned.updated_at != snap.updated_at,
                case.expected.updated_at_changed,
                "case '{}'",
                case.id
            );

            // Combined decisions + manifests keys must match expected decisions keys
            let mut actual_decision_keys: Vec<&str> = pruned
                .decisions
                .keys()
                .chain(pruned.manifests.keys())
                .map(String::as_str)
                .collect();
            actual_decision_keys.sort_unstable();
            let mut expected_decision_keys: Vec<&str> =
                case.expected.decisions.keys().map(String::as_str).collect();
            expected_decision_keys.sort_unstable();
            assert_eq!(
                actual_decision_keys, expected_decision_keys,
                "case '{}' decision keys mismatch",
                case.id
            );
        }
    }

    fn sample_release_graph() -> GraphDefinition {
        GraphDefinition {
            id: "release-pipeline".into(),
            description: None,
            nodes: vec![
                NodeDef::Task(TaskNodeDef {
                    id: "prepare".into(),
                    depends_on: vec![],
                    weight: 1.0,
                    run_when: RunCondition::default(),
                    has_run_when_predicate: false,
                    has_catch: false,
                    lane: "default".into(),
                    slots: 1,
                    timeout_ms: None,
                    retry: None,
                }),
                NodeDef::Branch(BranchNodeDef {
                    id: "gate".into(),
                    depends_on: vec!["prepare".into()],
                    weight: 1.0,
                    run_when: RunCondition::default(),
                    has_run_when_predicate: false,
                    has_catch: false,
                    on_failure: None,
                    cases: IndexMap::from([(
                        "release".into(),
                        vec![NodeDef::Task(TaskNodeDef {
                            id: "sign".into(),
                            depends_on: vec![],
                            weight: 1.0,
                            run_when: RunCondition::default(),
                            has_run_when_predicate: false,
                            has_catch: false,
                            lane: "default".into(),
                            slots: 1,
                            timeout_ms: None,
                            retry: None,
                        })],
                    )]),
                }),
                NodeDef::Loop(LoopNodeDef {
                    id: "verify-loop".into(),
                    depends_on: vec!["gate".into()],
                    weight: 1.0,
                    run_when: RunCondition::default(),
                    has_run_when_predicate: false,
                    has_catch: false,
                    on_failure: None,
                    max_iterations: 3,
                    has_while: false,
                    has_until: true,
                    require_convergence: true,
                    body: LoopBodyDef::Static {
                        nodes: vec![NodeDef::Task(TaskNodeDef {
                            id: "check".into(),
                            depends_on: vec![],
                            weight: 1.0,
                            run_when: RunCondition::default(),
                            has_run_when_predicate: false,
                            has_catch: false,
                            lane: "default".into(),
                            slots: 1,
                            timeout_ms: None,
                            retry: None,
                        })],
                    },
                }),
                NodeDef::Expand(ExpandNodeDef {
                    id: "publish-targets".into(),
                    depends_on: vec!["verify-loop".into()],
                    weight: 1.0,
                    run_when: RunCondition::default(),
                    has_run_when_predicate: false,
                    has_catch: false,
                    on_failure: None,
                    has_discover: true,
                }),
            ],
        }
    }

    #[test]
    fn validates_structural_checkpoint_compatibility_upfront() {
        let def = sample_release_graph();
        let fixture = load_fixture();
        let valid_cp = to_v1_checkpoint(&fixture.completed_workflow_snapshot);
        validate_checkpoint_compatibility(&def, &valid_cp).expect("valid checkpoint passes");

        // Wrong schema version
        let mut bad_ver = valid_cp.clone();
        bad_ver.schema_version = 99;
        assert_eq!(
            validate_checkpoint_compatibility(&def, &bad_ver)
                .unwrap_err()
                .code(),
            "GRAPH_CHECKPOINT_MISMATCH"
        );

        // Wrong graphId
        let mut bad_graph = valid_cp.clone();
        bad_graph.graph_id = "other".into();
        assert_eq!(
            validate_checkpoint_compatibility(&def, &bad_graph)
                .unwrap_err()
                .code(),
            "GRAPH_CHECKPOINT_MISMATCH"
        );

        // Unknown top-level node
        let mut bad_node = valid_cp.clone();
        bad_node
            .outputs
            .insert("release-pipeline/ghost".into(), json!(1));
        assert_eq!(
            validate_checkpoint_compatibility(&def, &bad_node)
                .unwrap_err()
                .code(),
            "GRAPH_CHECKPOINT_MISMATCH"
        );

        // Unknown branch case in decision
        let mut bad_branch = valid_cp.clone();
        bad_branch.decisions.insert(
            "release-pipeline/gate".into(),
            CheckpointDecision::Branch {
                selected_case: Some("canary".into()),
            },
        );
        assert_eq!(
            validate_checkpoint_compatibility(&def, &bad_branch)
                .unwrap_err()
                .code(),
            "GRAPH_CHECKPOINT_MISMATCH"
        );

        // Loop completed_iterations > max_iterations
        let mut bad_loop = valid_cp.clone();
        bad_loop.decisions.insert(
            "release-pipeline/verify-loop".into(),
            CheckpointDecision::Loop {
                completed_iterations: 5,
                needs_until_check: false,
                iteration_outputs: vec![],
            },
        );
        assert_eq!(
            validate_checkpoint_compatibility(&def, &bad_loop)
                .unwrap_err()
                .code(),
            "GRAPH_CHECKPOINT_MISMATCH"
        );

        // Manifest on non-expand node
        let mut bad_manifest = valid_cp.clone();
        bad_manifest
            .manifests
            .insert("release-pipeline/prepare".into(), json!(["x"]));
        assert_eq!(
            validate_checkpoint_compatibility(&def, &bad_manifest)
                .unwrap_err()
                .code(),
            "GRAPH_CHECKPOINT_MISMATCH"
        );

        // __proto__ key rejected in finite JSON validation
        let mut proto_obj = serde_json::Map::new();
        proto_obj.insert("__proto__".into(), json!(1));
        assert_eq!(
            validate_finite_json(&Value::Object(proto_obj), "test")
                .unwrap_err()
                .code(),
            "GRAPH_INVALID_SEGMENT"
        );
    }
}
