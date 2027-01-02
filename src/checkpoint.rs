//! Portable projection and recovery. No invocation handles, host references or lane grants.
use crate::workflow::{
    Failure, Fingerprint, Output, Resume, Rounds, Step, Workflow, valid_failures, valid_id,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub type Values = BTreeMap<String, Value>;
const SCHEMA: u32 = 1;
// Leave space for the definition and envelope when reloading a single frame.
const MAX_BYTES: usize = 24 * 1024;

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
        value: Value,
    },
    Invalidate {
        task: String,
        revision: u32,
    },
    Reset {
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
#[serde(tag = "status", rename_all = "camelCase", deny_unknown_fields)]
pub enum State {
    Ready,
    Running { attempt: Attempt },
    Completed,
    Failed { task: String, message: String },
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Snapshot {
    pub schema_version: u32,
    pub workflow_id: String,
    pub version: String,
    pub run_key: String,
    pub fingerprint: Fingerprint,
    pub revision: u32,
    pub writer: String,
    pub outputs: Values,
    pub metadata: Values,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rounds: Rounds,
    pub state: State,
}

fn portable(value: &Value, depth: usize) -> bool {
    match value {
        Value::Array(items) => depth < 48 && items.iter().all(|v| portable(v, depth + 1)),
        Value::Object(map) => depth < 48 && map.values().all(|v| portable(v, depth + 1)),
        Value::Number(n) => n
            .as_f64()
            .is_some_and(|n| n.abs() <= 9_007_199_254_740_991.0),
        _ => true,
    }
}

pub(super) struct Journal {
    pub workflow_id: String,
    version: String,
    pub run_key: String,
    pub revision: u32,
    pub writer: String,
    pub metadata: Values,
}

impl Journal {
    pub fn open(options: Durable, workflow: &mut Workflow) -> Result<(Self, Resume), &'static str> {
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
        if replay_safe
            .iter()
            .any(|id| !workflow.tails.contains_key(id))
        {
            return Err("unknown replay-safe task");
        }
        workflow.definition.replay_safe = replay_safe.into_iter().collect();
        let mut journal = Self {
            workflow_id,
            version,
            run_key,
            writer,
            revision: 0,
            metadata: Values::new(),
        };
        let Some(saved) = snapshot else {
            if recovery.is_some() {
                return Err("recovery requires a committed checkpoint");
            }
            journal.snapshot(workflow, None).check_size()?;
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
        saved.validate()?;
        journal.revision = saved.revision;
        if !matches!(recovery, Some(Recovery::Reset { .. })) {
            journal.metadata = saved.metadata;
        }
        workflow.rounds = saved.rounds;
        workflow.outputs = saved
            .outputs
            .into_iter()
            .map(|(id, value)| (id, Output::restored(value)))
            .collect();
        let interrupted = match saved.state {
            State::Failed { task, message } => {
                workflow.failure = Some(Failure {
                    task,
                    message,
                    invocation: None,
                });
                None
            }
            State::Running { attempt } => Some(attempt),
            _ => None,
        };
        let action = workflow.resume(interrupted, recovery, journal.revision)?;
        if matches!(action, Resume::Commit) {
            journal.snapshot(workflow, None).check_size()?;
        }
        Ok((journal, action))
    }

    pub fn snapshot(&self, workflow: &Workflow, attempt: Option<&Attempt>) -> Snapshot {
        let state = if let Some(attempt) = attempt {
            State::Running {
                attempt: attempt.clone(),
            }
        } else if let Some(failure) = &workflow.failure {
            State::Failed {
                task: failure.task.clone(),
                message: failure.message.clone(),
            }
        } else if workflow.completed() {
            State::Completed
        } else {
            State::Ready
        };
        Snapshot {
            schema_version: SCHEMA,
            workflow_id: self.workflow_id.clone(),
            version: self.version.clone(),
            run_key: self.run_key.clone(),
            fingerprint: workflow.definition.clone(),
            revision: self.revision,
            writer: self.writer.clone(),
            metadata: self.metadata.clone(),
            outputs: workflow
                .outputs
                .iter()
                .map(|(id, output)| (id.clone(), output.value.clone().expect("durable output")))
                .collect(),
            rounds: workflow.rounds.clone(),
            state,
        }
    }
}

impl Snapshot {
    fn validate(&self) -> Result<(), &'static str> {
        self.check_size()?;
        if self.revision == 0 || !valid_id(&self.writer) {
            return Err("invalid checkpoint revision or writer");
        }
        let tasks = &self.fingerprint.tasks;
        let ready = |id: &str| tasks.iter().any(|t| t.id == id && t.ready(&self.outputs));
        if self.outputs.keys().any(|id| !ready(id)) {
            return Err("checkpoint contains unknown or unreachable outputs");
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
                        && (round.repaired
                            || !matches!(&self.state, State::Failed { task, .. } if task == body)))
                {
                    return Err("inconsistent verification history");
                }
            }
        }
        if (self.outputs.len() == tasks.len()) != (self.state == State::Completed) {
            return Err("inconsistent checkpoint completion");
        }
        match &self.state {
            State::Running { attempt } => {
                let launch = attempt
                    .attempt_id
                    .rsplit_once(':')
                    .and_then(|(_, n)| n.parse::<u32>().ok())
                    .filter(|n| (1..=self.revision).contains(n))
                    .ok_or("invalid outstanding attempt")?;
                if !ready(&attempt.task)
                    || self.outputs.contains_key(&attempt.task)
                    || *attempt
                        != Attempt::new(
                            &self.workflow_id,
                            &self.run_key,
                            &attempt.task,
                            self.fingerprint.step(&attempt.task, &self.rounds),
                            &self.writer,
                            launch,
                        )
                {
                    return Err("invalid outstanding attempt");
                }
            }
            State::Failed { task, .. } if !ready(task) || self.outputs.contains_key(task) => {
                return Err("invalid failed task");
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn check_size(&self) -> Result<(), &'static str> {
        if !self
            .metadata
            .values()
            .chain(self.outputs.values())
            .all(|v| portable(v, 0))
        {
            return Err("non-portable checkpoint value");
        }
        if serde_json::to_vec(self)
            .map_err(|_| "invalid snapshot")?
            .len()
            > MAX_BYTES
        {
            return Err("checkpoint exceeds 24 KiB");
        }
        Ok(())
    }
}
