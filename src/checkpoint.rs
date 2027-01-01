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
    #[serde(default)]
    pub loops: Vec<VerificationLoop>,
    pub snapshot: Option<Snapshot>,
    pub recovery: Option<Recovery>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VerificationLoop {
    pub body: String,
    pub repair: String,
    pub max_iterations: u8,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckFailure {
    pub index: u8,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub failures: Vec<CheckFailure>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Round {
    failures: Vec<CheckFailure>,
    repaired: bool,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    loops: Vec<VerificationLoop>,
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
    pub rounds: BTreeMap<String, Vec<Round>>,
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

fn valid_failures(failures: &[CheckFailure]) -> bool {
    failures.len() <= 2
        && failures.iter().all(|f| f.index < 2 && valid_id(&f.reason))
        && failures
            .windows(2)
            .all(|pair| pair[0].index < pair[1].index)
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
            loops,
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
        let mut bodies = BTreeSet::new();
        let mut names: BTreeSet<_> = tasks.iter().map(|task| &task.id).collect();
        for policy in &loops {
            if !(1..=8).contains(&policy.max_iterations)
                || !tasks.iter().any(|t| t.id == policy.body)
                || !bodies.insert(&policy.body)
                || !names.insert(&policy.repair)
                || !valid_id(&policy.repair)
            {
                return Err("invalid verification loop, bound or callback identity");
            }
        }
        // Compare the bounded definition itself, including tie order, rather than a hash.
        let fingerprint = Fingerprint {
            tasks: tasks.to_vec(),
            priority,
            replay_safe: replay_safe.into_iter().collect(),
            loops,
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
                rounds: BTreeMap::new(),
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
        for (body, rounds) in &self.rounds {
            let policy = self.policy(body).ok_or("unknown checkpoint loop")?;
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
                            || !matches!(&self.state,State::Failed{task,..} if task==body)))
                {
                    return Err("inconsistent verification history");
                }
            }
        }
        for policy in &self.fingerprint.loops {
            if let Some(value) = self.outputs.get(&policy.body)
                && value != &serde_json::json!({"failures":[]})
            {
                return Err("invalid completed verification");
            }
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
                    || (attempt.callback.as_deref(), attempt.iteration)
                        != self.loop_identity(&attempt.task)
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

    fn policy(&self, task: &str) -> Option<&VerificationLoop> {
        self.fingerprint.loops.iter().find(|p| p.body == task)
    }

    pub(crate) fn step<'a>(&'a self, task: &'a str) -> (&'a str, u8, Vec<CheckFailure>) {
        let Some(policy) = self.policy(task) else {
            return (task, 1, vec![]);
        };
        let rounds = self.rounds.get(task).map(Vec::as_slice).unwrap_or_default();
        if let Some(last) = rounds.last()
            && !last.repaired
        {
            return (&policy.repair, rounds.len() as u8, last.failures.clone());
        }
        (task, rounds.len() as u8 + 1, vec![])
    }

    fn loop_identity<'a>(&'a self, task: &'a str) -> (Option<&'a str>, Option<u8>) {
        if self.policy(task).is_none() {
            return (None, None);
        }
        let (callback, iteration, _) = self.step(task);
        (Some(callback), Some(iteration))
    }

    fn operation_key(&self, task: &str) -> String {
        if let (Some(callback), Some(iteration)) = self.loop_identity(task) {
            return serde_json::json!([self.workflow_id, self.run_key, task, callback, iteration])
                .to_string();
        }
        serde_json::json!([self.workflow_id, self.run_key, task]).to_string()
    }

    pub(crate) fn launch(&mut self, task: &str, revision: u32) {
        let (callback, iteration) = self.loop_identity(task);
        self.state = State::Running {
            attempt: Attempt {
                task: task.to_owned(),
                callback: callback.map(str::to_owned),
                iteration,
                operation_key: self.operation_key(task),
                attempt_id: format!("{}:{revision}", self.writer),
            },
        };
    }

    pub(crate) fn complete(&mut self, task: String, value: Value) {
        if let Some(policy) = self.policy(&task) {
            let bound = policy.max_iterations;
            if let Some(last) = self.rounds.get_mut(&task).and_then(|r| r.last_mut())
                && !last.repaired
            {
                last.repaired = true;
                self.state = State::Ready;
                return;
            }
            let Ok(checks) = serde_json::from_value::<Verification>(value.clone()) else {
                self.state = State::Failed {
                    task,
                    message: "verification requires a check report".into(),
                };
                return;
            };
            if !valid_failures(&checks.failures) {
                self.state = State::Failed {
                    task,
                    message: "invalid check failures".into(),
                };
                return;
            }
            if !checks.failures.is_empty() {
                let rounds = self.rounds.entry(task.clone()).or_default();
                let message = "verification exhausted".to_owned();
                rounds.push(Round {
                    failures: checks.failures,
                    repaired: false,
                });
                self.state = if rounds.len() == bound as usize {
                    State::Failed { task, message }
                } else {
                    State::Ready
                };
                return;
            }
        }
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
                if !self
                    .fingerprint
                    .replay_safe
                    .contains(self.step(&attempt.task).0)
                {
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
                if let State::Running { attempt } = &self.state
                    && (attempt.task != task
                        || !self.fingerprint.replay_safe.contains(self.step(&task).0))
                {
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
                // Restarting a replay-safe check must not buy back a spent repair.
                self.rounds.retain(|id, _| {
                    !removed.contains(id)
                        || matches!(&self.state, State::Running { attempt } if attempt.task == *id)
                });
                if !matches!(&self.state, State::Failed { task, .. } if !removed.contains(task)) {
                    self.state = State::Ready;
                }
            }
            Recovery::Reset { .. } => {
                if matches!(self.state, State::Running { .. }) {
                    return Err("reconcile outstanding attempt before reset");
                }
                self.outputs.clear();
                self.rounds.clear();
                self.metadata.clear();
                self.state = State::Ready;
            }
        }
        self.check_size()?;
        Ok(Resume::Commit)
    }
}
