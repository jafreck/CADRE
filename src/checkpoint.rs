//! Portable projection and recovery. No invocation handles, host references or lane grants.
use crate::schema;
use crate::workflow::{
    Expansion, Failure, Fingerprint, Output, Resume, RetryState, Rounds, Step, Workflow,
    valid_failures, valid_id,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

pub type Values = BTreeMap<String, Value>;
const SCHEMA: u32 = 3;

// Count compact JSON bytes without allocating another copy of the payload.
pub(super) fn encoded_size(value: &impl Serialize, budget: usize) -> Result<usize, &'static str> {
    struct Remaining(usize);
    impl Write for Remaining {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(io::ErrorKind::FileTooLarge)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut remaining = Remaining(budget);
    serde_json::to_writer(&mut remaining, value).map_err(|error| {
        if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
            "SNAPSHOT_TOO_LARGE"
        } else {
            "invalid snapshot"
        }
    })?;
    Ok(budget - remaining.0)
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Durable {
    pub workflow_id: String,
    pub version: String,
    pub run_key: String,
    pub writer: String,
    pub replay_safe: Vec<String>,
    pub snapshot: Option<Snapshot>,
    pub recovery: Option<Recovery>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Recovery {
    Retry {
        attempt_id: String,
        revision: u32,
    },
    Complete {
        attempt_id: String,
        revision: u32,
        #[serde(deserialize_with = "schema::read_value")]
        value: Value,
    },
    Invalidate {
        task: String,
        revision: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Attempt {
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<u8>,
    pub operation_key: String,
    pub attempt_id: String,
}

impl Attempt {
    pub(super) fn new(
        workflow_id: &str,
        run_key: &str,
        task: &str,
        step: Step<'_>,
        writer: &str,
        revision: u32,
    ) -> Self {
        let operation_key = match step.iteration {
            Some(iteration) => {
                serde_json::json!([workflow_id, run_key, task, step.callback, iteration])
            }
            None => serde_json::json!([workflow_id, run_key, task]),
        };
        Self {
            task: task.into(),
            callback: step.iteration.map(|_| step.callback.to_owned()),
            iteration: step.iteration,
            operation_key: operation_key.to_string(),
            attempt_id: format!("{writer}:{revision}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Snapshot {
    pub schema_version: u32,
    pub workflow_id: String,
    pub version: String,
    pub run_key: String,
    pub fingerprint: Fingerprint,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expansions: Vec<Expansion>,
    pub revision: u32,
    pub writer: String,
    #[serde(deserialize_with = "schema::read_outputs")]
    pub outputs: Values,
    pub metadata: Values,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rounds: Rounds,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub retries: BTreeMap<String, RetryState>,
    pub attempts: Vec<Attempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

pub(super) struct Journal {
    pub budget: usize,
    pub workflow_id: String,
    version: String,
    pub run_key: String,
    pub revision: u32,
    pub writer: String,
    pub metadata: Values,
    pub attempts: Vec<Attempt>,
}

impl Journal {
    pub fn open(
        options: Durable,
        workflow: &mut Workflow,
        budget: usize,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(Self, Resume), &'static str> {
        let Durable {
            workflow_id,
            version,
            run_key,
            writer,
            replay_safe,
            snapshot,
            recovery,
        } = options;
        if ![&workflow_id, &version, &run_key, &writer]
            .into_iter()
            .all(|s| valid_id(s))
        {
            return Err("invalid workflow ID, version, run key or writer ID");
        }
        if replay_safe.iter().any(|id| {
            !workflow
                .definition
                .tasks
                .iter()
                .any(|task| task.id == *id && !task.expand)
        }) {
            return Err("unknown replay-safe task");
        }
        workflow.definition.replay_safe = replay_safe.into_iter().collect();
        let mut journal = Self {
            budget,
            workflow_id,
            version,
            run_key,
            writer,
            revision: 0,
            metadata: Values::new(),
            attempts: Vec::new(),
        };
        let Some(mut saved) = snapshot else {
            if recovery.is_some() {
                return Err("recovery requires a committed checkpoint");
            }
            journal.snapshot(workflow, false).check_size(budget)?;
            return Ok((journal, Resume::Continue));
        };
        if saved.schema_version != SCHEMA {
            return Err("unsupported checkpoint schema");
        }
        if saved.workflow_id != journal.workflow_id || saved.run_key != journal.run_key {
            return Err("checkpoint belongs to another workflow or run");
        }
        if saved.version != journal.version {
            return Err("workflow version mismatch");
        }
        if saved.fingerprint != workflow.definition {
            return Err("workflow structure or policy mismatch");
        }
        saved.check_size(budget)?;
        for expansion in std::mem::take(&mut saved.expansions) {
            if !workflow.manifest_ready(&expansion.id, &saved.outputs) {
                return Err("missing committed manifest");
            }
            workflow.install(expansion, lanes)?;
        }
        saved.validate(workflow)?;
        journal.revision = saved.revision;
        journal.metadata = saved.metadata;
        workflow.rounds = saved.rounds;
        workflow.retries = saved.retries;
        workflow.outputs = saved
            .outputs
            .into_iter()
            .map(|(id, value)| (id, Output::restored(value)))
            .collect();
        workflow.failure = saved.failure;
        journal.attempts = saved.attempts;
        let pruning = matches!(recovery, Some(Recovery::Invalidate { .. }));
        let action = workflow.resume(&mut journal.attempts, recovery, journal.revision)?;
        if pruning {
            workflow.prune_expansions(lanes)?;
        }
        Ok((journal, action))
    }

    pub fn snapshot(&mut self, workflow: &mut Workflow, terminal: bool) -> Snapshot {
        // Once only host references or a terminal failure are needed, move
        // the portable data into the outgoing snapshot instead of copying it.
        fn project<T: Clone + Default>(value: &mut T, terminal: bool) -> T {
            if terminal {
                std::mem::take(value)
            } else {
                value.clone()
            }
        }
        Snapshot {
            schema_version: SCHEMA,
            workflow_id: self.workflow_id.clone(),
            version: self.version.clone(),
            run_key: self.run_key.clone(),
            fingerprint: workflow.fingerprint(),
            expansions: workflow.expansions(),
            revision: self.revision,
            writer: self.writer.clone(),
            metadata: project(&mut self.metadata, terminal),
            outputs: workflow
                .outputs
                .iter_mut()
                .filter_map(|(id, output)| {
                    project(&mut output.value, terminal).map(|value| (id.clone(), value))
                })
                .collect(),
            rounds: project(&mut workflow.rounds, terminal),
            retries: project(&mut workflow.retries, terminal),
            attempts: project(&mut self.attempts, terminal),
            failure: workflow.failure.as_ref().map(|failure| Failure {
                invocation: None,
                ..failure.clone()
            }),
        }
    }
}

impl Snapshot {
    fn validate(&self, workflow: &Workflow) -> Result<(), &'static str> {
        if self.revision == 0 || !valid_id(&self.writer) {
            return Err("invalid checkpoint revision or writer");
        }
        let tasks = &workflow.definition.tasks;
        let done = workflow.completed_indices(&self.outputs);
        let ready = |id: &str| workflow.ready_leaf(id, &done);
        let failed = |id: &str| self.failure.as_ref().is_some_and(|f| f.task == id);
        for (id, value) in &self.outputs {
            if !ready(id) {
                return Err("checkpoint contains unknown or unreachable outputs");
            }
            workflow.validate_output(id, value)?;
        }
        // Each spent retry requires a launch revision and a settled failure.
        let spent = |r: &RetryState| {
            2 * (u32::from(r.feedback.infrastructure) + u32::from(r.feedback.corrections))
        };
        let mut retry_revisions = 0;
        let mut settled_retry = false;
        for (id, retry) in &self.retries {
            let policy = tasks
                .iter()
                .find(|task| task.id == *id)
                .and_then(|task| task.retry)
                .ok_or("unknown checkpoint retry policy")?;
            if !ready(id) || !retry.valid(policy) {
                return Err("invalid checkpoint retry history");
            }
            retry_revisions += spent(retry);
            if self.outputs.contains_key(id) || failed(id) {
                // Final launches remain distinct, but sibling receipts can
                // share a single progress (or terminal drain) revision.
                retry_revisions += 1;
                settled_retry = true;
            }
        }
        retry_revisions += u32::from(settled_retry);
        if retry_revisions > self.revision {
            return Err("inconsistent checkpoint retry revisions");
        }
        for (body, rounds) in &self.rounds {
            let policy = self
                .fingerprint
                .loops
                .iter()
                .find(|p| p.body == *body)
                .ok_or("unknown checkpoint loop")?;
            if !ready(body) || rounds.is_empty() || rounds.len() > policy.max_iterations as usize {
                return Err("invalid verification history");
            }
            for (index, round) in rounds.iter().enumerate() {
                if round.failures.is_empty()
                    || !valid_failures(&round.failures)
                    || (!round.repaired
                        && (index + 1 != rounds.len() || self.outputs.contains_key(body)))
                    || (index + 1 == policy.max_iterations as usize
                        && (round.repaired || !failed(body)))
                {
                    return Err("inconsistent verification history");
                }
            }
        }
        if let Some(failure) = &self.failure
            && (self.outputs.contains_key(&failure.task)
                || (!ready(&failure.task) && !workflow.ready_builder(&failure.task, &done)))
        {
            return Err("invalid failed task");
        }
        let attempts = &self.attempts;
        if attempts.len() > tasks.len() || retry_revisions + attempts.len() as u32 > self.revision {
            return Err("invalid outstanding attempts");
        }
        let mut seen = BTreeSet::new();
        let mut previous = 0;
        for attempt in attempts {
            // A later reconciliation can have a different writer from
            // the original launch. Launch revisions are unique and ordered.
            let (writer, revision) = attempt
                .attempt_id
                .rsplit_once(':')
                .ok_or("invalid outstanding attempt")?;
            let launch = revision
                .parse::<u32>()
                .map_err(|_| "invalid outstanding attempt")?;
            if !valid_id(writer)
                || launch <= previous
                || launch > self.revision
                || (launch == self.revision && writer != self.writer)
                || !seen.insert(&attempt.task)
                || !ready(&attempt.task)
                || self
                    .retries
                    .get(&attempt.task)
                    .is_some_and(|r| launch <= spent(r))
                || failed(&attempt.task)
                || self.outputs.contains_key(&attempt.task)
                || *attempt
                    != Attempt::new(
                        &self.workflow_id,
                        &self.run_key,
                        &attempt.task,
                        self.fingerprint.step(&attempt.task, &self.rounds),
                        writer,
                        launch,
                    )
            {
                return Err("invalid outstanding attempt");
            }
            previous = launch;
        }
        Ok(())
    }

    pub(crate) fn check_size(&self, budget: usize) -> Result<(), &'static str> {
        // Leaf outputs already pass validate_output on acceptance and restore.
        if !self.metadata.values().all(schema::portable) {
            return Err("non-portable checkpoint value");
        }
        encoded_size(self, budget).map(|_| ())
    }
}
