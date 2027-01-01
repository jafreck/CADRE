//! Portable state only. No invocation handles, host references or lane grants.
use crate::Task;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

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
    pub operation_key: String,
    pub attempt_id: String,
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
pub struct Fingerprint {
    tasks: Vec<Task>,
    priority: i32,
    replay_safe: BTreeSet<String>,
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
    pub state: State,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Resume {
    Continue,
    Commit,
    Uncertain(Attempt),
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

fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && !s.trim().is_empty()
}

impl Snapshot {
    pub(crate) fn open(
        options: Durable,
        tasks: &[Task],
        priority: i32,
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
        if replay_safe
            .iter()
            .any(|id| !tasks.iter().any(|t| &t.id == id))
        {
            return Err("unknown replay-safe task");
        }
        // Compare the bounded definition itself, including tie order, rather than a hash.
        let fingerprint = Fingerprint {
            tasks: tasks.to_vec(),
            priority,
            replay_safe: replay_safe.into_iter().collect(),
        };
        let Some(mut saved) = snapshot else {
            if recovery.is_some() {
                return Err("recovery requires a committed checkpoint");
            }
            let fresh = Self {
                schema_version: SCHEMA,
                workflow_id,
                version,
                run_key,
                fingerprint,
                writer,
                revision: 0,
                outputs: Values::new(),
                metadata: Values::new(),
                state: State::Ready,
            };
            fresh.check_size()?;
            return Ok((fresh, Resume::Continue));
        };
        if saved.schema_version != SCHEMA {
            return Err("unsupported checkpoint schema");
        }
        if saved.workflow_id != workflow_id || saved.run_key != run_key {
            return Err("checkpoint belongs to another workflow or run");
        }
        if saved.version != version {
            return Err("workflow version mismatch");
        }
        if saved.fingerprint != fingerprint {
            return Err("workflow structure or policy mismatch");
        }
        saved.validate()?;
        let action = saved.recover(recovery)?;
        saved.writer = writer;
        Ok((saved, action))
    }

    fn validate(&self) -> Result<(), &'static str> {
        self.check_size()?;
        if self.revision == 0 || !valid_id(&self.writer) {
            return Err("invalid checkpoint revision or writer");
        }
        let tasks = &self.fingerprint.tasks;
        let ready = |id: &str| {
            tasks.iter().any(|t| {
                t.id == id
                    && t.dependencies
                        .iter()
                        .all(|dep| self.outputs.contains_key(dep))
            })
        };
        if self.outputs.keys().any(|id| !ready(id)) {
            return Err("checkpoint contains unknown or unreachable outputs");
        }
        if (self.outputs.len() == tasks.len()) != (self.state == State::Completed) {
            return Err("inconsistent checkpoint completion");
        }
        match &self.state {
            State::Running { attempt } => {
                let launch = attempt.attempt_id.rsplit_once(':').and_then(|(writer, n)| {
                    (writer == self.writer)
                        .then(|| n.parse::<u32>().ok())
                        .flatten()
                });
                if !ready(&attempt.task)
                    || self.outputs.contains_key(&attempt.task)
                    || attempt.operation_key != self.operation_key(&attempt.task)
                    || !launch.is_some_and(|n| n > 0 && n <= self.revision)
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

    fn operation_key(&self, task: &str) -> String {
        serde_json::json!([self.workflow_id, self.run_key, task]).to_string()
    }

    pub(crate) fn launch(&mut self, task: &str, revision: u32) {
        self.state = State::Running {
            attempt: Attempt {
                task: task.to_owned(),
                operation_key: self.operation_key(task),
                attempt_id: format!("{}:{revision}", self.writer),
            },
        };
    }

    pub(crate) fn complete(&mut self, task: String, value: Value) {
        self.outputs.insert(task, value);
        self.state = if self.outputs.len() == self.fingerprint.tasks.len() {
            State::Completed
        } else {
            State::Ready
        };
    }

    fn recover(&mut self, decision: Option<Recovery>) -> Result<Resume, &'static str> {
        let Some(decision) = decision else {
            if let State::Running { attempt } = &self.state {
                if !self.fingerprint.replay_safe.contains(&attempt.task) {
                    return Ok(Resume::Uncertain(attempt.clone()));
                }
                self.state = State::Ready;
            }
            return Ok(Resume::Continue);
        };
        let revision = match &decision {
            Recovery::Retry { revision, .. }
            | Recovery::Complete { revision, .. }
            | Recovery::Invalidate { revision, .. }
            | Recovery::Reset { revision } => *revision,
        };
        if revision != self.revision {
            return Err("stale recovery revision");
        }
        match decision {
            Recovery::Complete { ref attempt_id, .. } | Recovery::Retry { ref attempt_id, .. } => {
                let State::Running { attempt } = &self.state else {
                    return Err("no outstanding attempt");
                };
                if &attempt.attempt_id != attempt_id {
                    return Err("stale reconciliation attempt");
                }
                if let Recovery::Complete { value, .. } = decision {
                    self.complete(attempt.task.clone(), value);
                } else {
                    self.state = State::Ready;
                    return Ok(Resume::Continue);
                }
            }
            Recovery::Invalidate { task, .. } => {
                if matches!(self.state, State::Running { .. }) {
                    return Err("reconcile outstanding attempt before invalidation");
                }
                if !self.fingerprint.tasks.iter().any(|t| t.id == task) {
                    return Err("unknown invalidation target");
                }
                let mut removed = BTreeSet::from([task]);
                loop {
                    let before = removed.len();
                    for t in &self.fingerprint.tasks {
                        if t.dependencies.iter().any(|id| removed.contains(id)) {
                            removed.insert(t.id.clone());
                        }
                    }
                    if before == removed.len() {
                        break;
                    }
                }
                self.outputs.retain(|id, _| !removed.contains(id));
                if !matches!(&self.state, State::Failed { task, .. } if !removed.contains(task)) {
                    self.state = State::Ready;
                }
            }
            Recovery::Reset { .. } => {
                if matches!(self.state, State::Running { .. }) {
                    return Err("reconcile outstanding attempt before reset");
                }
                self.outputs.clear();
                self.metadata.clear();
                self.state = State::Ready;
            }
        }
        self.check_size()?;
        Ok(Resume::Commit)
    }
}
