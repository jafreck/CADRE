//! The graph and its transitions, independent of how progress is committed.
use crate::schema::{self, Schema};
use crate::{Attempt, PROCESS_LIMIT, Recovery};
use jsonschema::Validator;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MAX_TASKS: usize = 1024;
pub(super) const MAX_ITERATIONS: u8 = 8;
pub(super) const MAX_RETRIES: u8 = 8;
const MAX_DELAY_MS: u32 = 60_000;

fn default_lane() -> String {
    "default".into()
}

fn default_weight() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Task {
    pub id: String,
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub expand: bool,
    #[serde(default = "default_lane")]
    pub lane: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Schema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
}

impl Task {
    pub(super) fn ready<T>(&self, outputs: &BTreeMap<String, T>) -> bool {
        self.dependencies.iter().all(|id| outputs.contains_key(id))
    }
}

/// Authorizes fresh callback grants, not implicit agent launches. Each budget
/// permits up to eight retries. The delay plus any rate-limit hint is capped
/// at 60 seconds, and unfinished retries restart their full delay on resume.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetryPolicy {
    pub infrastructure: u8,
    pub corrections: u8,
    pub delay_ms: u32,
}

/// Last retryable failure and cumulative budgets consumed by this task.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    pub code: String,
    pub infrastructure: u8,
    pub corrections: u8,
}

enum RetryKind {
    RateLimit,
    Correction,
}

impl Retry {
    fn kind(&self) -> Option<RetryKind> {
        match self.code.as_str() {
            "RATE_LIMITED" => Some(RetryKind::RateLimit),
            "INVALID_JSON" | "INVALID_RESULT" | "MISSING_RESULT" => Some(RetryKind::Correction),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetryState {
    pub feedback: Retry,
    pub delay_ms: u32,
}

impl RetryState {
    pub(super) fn valid(&self, policy: RetryPolicy) -> bool {
        let retry = &self.feedback;
        retry.infrastructure <= policy.infrastructure
            && retry.corrections <= policy.corrections
            && match retry.kind() {
                Some(RetryKind::RateLimit) => {
                    retry.infrastructure > 0
                        && (policy.delay_ms..=MAX_DELAY_MS).contains(&self.delay_ms)
                }
                Some(RetryKind::Correction) => {
                    retry.corrections > 0 && self.delay_ms == policy.delay_ms
                }
                None => false,
            }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VerificationLoop {
    pub body: String,
    pub repair: String,
    pub max_iterations: u8,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckFailure {
    pub index: u8,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<crate::execution::CommandLog>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandSettlement {
    pub status: crate::execution::Status,
    pub exit_code: Option<i32>,
    pub log: Option<crate::execution::CommandLog>,
    pub service_error: Option<&'static str>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    pub failures: Vec<CheckFailure>,
    pub commands: Vec<CommandSettlement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<CheckFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Round {
    pub(super) failures: Vec<CheckFailure>,
    pub(super) repaired: bool,
}

pub(super) type Rounds = BTreeMap<String, Vec<Round>>;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Fingerprint {
    pub(super) tasks: Vec<Task>,
    pub(super) priority: i32,
    pub(super) replay_safe: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) loops: Vec<VerificationLoop>,
}

pub(super) fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && !s.trim().is_empty()
}

pub(super) fn valid_failures(failures: &[CheckFailure]) -> bool {
    failures.len() <= 16
        && failures.iter().all(|f| {
            valid_id(&f.reason)
                && match &f.policy {
                    Some(name) => valid_id(name) && f.index < 16 && f.log.is_none(),
                    None => {
                        usize::from(f.index) < PROCESS_LIMIT
                            && f.log.as_ref().is_none_or(|l| l.complete && valid_id(&l.id))
                    }
                }
        })
        && failures
            .windows(2)
            .all(|pair| pair[0].index < pair[1].index)
}

pub(super) struct Step<'a> {
    pub callback: &'a str,
    pub iteration: Option<u8>,
    role: Role<'a>,
}

enum Role<'a> {
    Task,
    Verify(u8),
    Repair(&'a [CheckFailure]),
}

impl Step<'_> {
    pub fn failures(&self) -> Vec<CheckFailure> {
        match self.role {
            Role::Repair(failures) => failures.to_vec(),
            _ => vec![],
        }
    }
}

impl Fingerprint {
    pub(super) fn step<'a>(&'a self, task: &'a str, rounds: &'a Rounds) -> Step<'a> {
        let Some(policy) = self.loops.iter().find(|p| p.body == task) else {
            return Step {
                callback: task,
                iteration: None,
                role: Role::Task,
            };
        };
        let history = rounds.get(task).map(Vec::as_slice).unwrap_or_default();
        if let Some(last) = history.last().filter(|round| !round.repaired) {
            Step {
                callback: &policy.repair,
                iteration: Some(history.len() as u8),
                role: Role::Repair(&last.failures),
            }
        } else {
            Step {
                callback: task,
                iteration: Some(history.len() as u8 + 1),
                role: Role::Verify(policy.max_iterations),
            }
        }
    }
}

pub(super) struct Output {
    // Restored values receive a fresh host reference only after the commit barrier.
    pub reference: Option<u32>,
    pub value: Option<Value>,
}

impl Output {
    pub fn restored(value: Value) -> Self {
        Self {
            reference: None,
            value: Some(value),
        }
    }
}

pub(super) struct Failure {
    pub task: String,
    pub message: String,
    pub invocation: Option<u32>,
}

pub(super) enum Resume {
    Continue,
    Commit,
}

pub(super) struct Workflow {
    pub definition: Fingerprint,
    pub original: Option<Vec<Task>>,
    pub expansions: Vec<Expansion>,
    validators: BTreeMap<String, Validator>,
    pub tails: BTreeMap<String, u32>,
    pub outputs: BTreeMap<String, Output>,
    pub rounds: Rounds,
    pub retries: BTreeMap<String, RetryState>,
    pub failure: Option<Failure>,
}

impl Workflow {
    pub fn analyze(
        priority: i32,
        tasks: Vec<Task>,
        loops: Vec<VerificationLoop>,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(Self, Vec<String>), &'static str> {
        if !(1..=MAX_TASKS).contains(&tasks.len()) {
            return Err("expected 1 to 1024 tasks");
        }
        let mut ids = BTreeSet::new();
        let mut validators = BTreeMap::new();
        for task in &tasks {
            if !(1..=64).contains(&task.id.len()) || !ids.insert(&task.id) {
                return Err("task IDs must be unique and 1 to 64 bytes");
            }
            if task.lane != "default" && !lanes.contains_key(&task.lane) {
                return Err("unknown task lane");
            }
            if let Some(policy) = task.retry
                && (task.expand
                    || loops.iter().any(|l| l.body == task.id)
                    || policy.infrastructure > MAX_RETRIES
                    || policy.corrections > MAX_RETRIES
                    || policy.delay_ms > MAX_DELAY_MS)
            {
                return Err("invalid callback retry policy or bound");
            }
            if task.expand
                && (task.dependencies.len() != 1
                    || task.output_schema.is_some()
                    || loops.iter().any(|l| l.body == task.id))
            {
                return Err("an expansion requires exactly one manifest task");
            }
            if let Some(schema) = &task.output_schema {
                validators.insert(task.id.clone(), schema.compile()?);
            }
        }
        for task in &tasks {
            let mut seen = BTreeSet::new();
            for dep in &task.dependencies {
                if !ids.contains(dep) || !seen.insert(dep) {
                    return Err("unknown or duplicate dependency");
                }
            }
        }
        let mut bodies = BTreeSet::new();
        let mut repairs = BTreeSet::new();
        for policy in &loops {
            if !(1..=MAX_ITERATIONS).contains(&policy.max_iterations)
                || !ids.contains(&policy.body)
                || !bodies.insert(&policy.body)
                || ids.contains(&policy.repair)
                || !repairs.insert(&policy.repair)
                || !valid_id(&policy.repair)
            {
                return Err("invalid verification loop, bound or callback identity");
            }
        }

        // Break topological ties by declaration order. In reverse, each task
        // contributes its full tail to the maximum of each predecessor.
        let mut order = Vec::with_capacity(tasks.len());
        let mut tails = BTreeMap::new();
        while order.len() < tasks.len() {
            let task = tasks
                .iter()
                .find(|t| !tails.contains_key(&t.id) && t.ready(&tails))
                .ok_or("dependency cycle")?;
            order.push(task);
            tails.insert(task.id.clone(), 0);
        }
        for task in order.iter().rev() {
            let tail = task
                .weight
                .checked_add(tails[&task.id])
                .ok_or("critical path weight overflow")?;
            tails.insert(task.id.clone(), tail);
            for dep in &task.dependencies {
                let longest = tails.get_mut(dep).unwrap();
                *longest = (*longest).max(tail);
            }
        }
        let order = order.into_iter().map(|t| t.id.clone()).collect();
        Ok((
            Self {
                definition: Fingerprint {
                    tasks,
                    priority,
                    loops,
                    replay_safe: BTreeSet::new(),
                },
                validators,
                original: None,
                expansions: Vec::new(),
                tails,
                outputs: BTreeMap::new(),
                rounds: Rounds::new(),
                retries: BTreeMap::new(),
                failure: None,
            },
            order,
        ))
    }

    pub fn validate_output(&self, task: &str, value: &Value) -> Result<(), &'static str> {
        schema::validate(value, self.validators.get(task))
    }

    pub fn expects_portable_output(&self, task: &Task) -> bool {
        task.output_schema.is_some()
            && !matches!(
                self.definition.step(&task.id, &self.rounds).role,
                Role::Repair(_)
            )
    }

    pub fn retry(&mut self, index: usize, code: &str, retry_after_ms: Option<u32>) -> Option<u32> {
        let task = &self.definition.tasks[index];
        let policy = task.retry?;
        let mut feedback = self
            .retries
            .get(&task.id)
            .map(|state| state.feedback.clone())
            .unwrap_or_default();
        feedback.code = code.to_owned();
        let delay_ms = match feedback.kind()? {
            RetryKind::RateLimit if feedback.infrastructure < policy.infrastructure => {
                feedback.infrastructure += 1;
                policy
                    .delay_ms
                    .saturating_add(retry_after_ms.unwrap_or(0))
                    .min(MAX_DELAY_MS)
            }
            RetryKind::Correction if feedback.corrections < policy.corrections => {
                feedback.corrections += 1;
                policy.delay_ms
            }
            _ => return None,
        };
        self.retries
            .insert(task.id.clone(), RetryState { feedback, delay_ms });
        Some(delay_ms)
    }

    pub fn complete(
        &mut self,
        task: &str,
        mut output: Output,
        verification: Option<Verification>,
        durable: bool,
    ) -> Result<(), &'static str> {
        match self.definition.step(task, &self.rounds).role {
            Role::Task => {}
            Role::Repair(_) => {
                self.rounds
                    .get_mut(task)
                    .and_then(|history| history.last_mut())
                    .expect("a repair follows a failed round")
                    .repaired = true;
                return Ok(());
            }
            Role::Verify(bound) => {
                let Verification {
                    failures,
                    advisories,
                    error_code,
                    ..
                } = verification.ok_or("verification requires a check report")?;
                if let Some(error) = error_code {
                    return Err(error);
                }
                if !valid_failures(&failures) || !valid_failures(&advisories) {
                    return Err("invalid check failures");
                }
                if !failures.is_empty() {
                    let history = self.rounds.entry(task.to_owned()).or_default();
                    history.push(Round {
                        failures,
                        repaired: false,
                    });
                    if history.len() >= usize::from(bound) {
                        return Err("verification exhausted");
                    }
                    return Ok(());
                }
            }
        }
        if let Some(value) = &output.value {
            self.validate_output(task, value)?;
        }
        if !durable {
            output.value = None;
        }
        self.outputs.insert(task.to_owned(), output);
        Ok(())
    }

    pub fn completed(&self) -> bool {
        self.outputs.len() == self.definition.tasks.len()
    }

    pub fn uncertain(&self, attempts: &[Attempt]) -> Option<usize> {
        attempts.iter().position(|attempt| {
            let callback = attempt.callback.as_ref().unwrap_or(&attempt.task);
            !self.definition.replay_safe.contains(callback)
        })
    }

    pub fn resume(
        &mut self,
        interrupted: &mut Vec<Attempt>,
        decision: Option<Recovery>,
        committed: u32,
    ) -> Result<Resume, &'static str> {
        let uncertain = self.uncertain(interrupted);
        let Some(decision) = decision else {
            if uncertain.is_none() {
                interrupted.clear();
            }
            return Ok(Resume::Continue);
        };
        let revision = match &decision {
            Recovery::Retry { revision, .. }
            | Recovery::Complete { revision, .. }
            | Recovery::Invalidate { revision, .. }
            | Recovery::Reset { revision } => *revision,
        };
        if revision != committed {
            return Err("stale recovery revision");
        }
        match decision {
            Recovery::Complete { ref attempt_id, .. } | Recovery::Retry { ref attempt_id, .. } => {
                let index = uncertain.ok_or("no outstanding uncertain attempt")?;
                let attempt = &interrupted[index];
                if &attempt.attempt_id != attempt_id {
                    return Err("stale reconciliation attempt");
                }
                let attempt = interrupted.remove(index);
                // A retry without further uncertainties commits the decision
                // together with the next launch, as in a single-slot run.
                if self.uncertain(interrupted).is_none() {
                    interrupted.clear();
                }
                if let Recovery::Complete { value, .. } = decision {
                    self.complete(&attempt.task, Output::restored(value), None, true)?;
                } else if interrupted.is_empty() {
                    return Ok(Resume::Continue);
                }
            }
            Recovery::Invalidate { task, .. } => {
                if uncertain.is_some()
                    || (!interrupted.is_empty() && !interrupted.iter().any(|a| a.task == task))
                {
                    return Err("reconcile outstanding attempt before invalidation");
                }
                self.invalidate(task, !interrupted.is_empty())?;
                interrupted.clear();
            }
            Recovery::Reset { .. } => {
                if !interrupted.is_empty() {
                    return Err("reconcile outstanding attempt before reset");
                }
                self.outputs.clear();
                self.rounds.clear();
                self.retries.clear();
                self.failure = None;
            }
        }
        Ok(Resume::Commit)
    }

    fn invalidate(&mut self, task: String, interrupted: bool) -> Result<(), &'static str> {
        if !self.tails.contains_key(&task) {
            return Err("unknown invalidation target");
        }
        let mut removed = BTreeSet::from([task.clone()]);
        // Explicitly invalidating a composite drops its subtree. Recomputing
        // a join because one child changed must preserve the other children.
        for expansion in &self.expansions {
            if removed.contains(&expansion.id) {
                removed.extend(expansion.tasks.iter().map(|t| t.id.clone()));
            }
        }
        loop {
            let before = removed.len();
            for t in &self.definition.tasks {
                if t.dependencies.iter().any(|id| removed.contains(id)) {
                    removed.insert(t.id.clone());
                }
            }
            if before == removed.len() {
                break;
            }
        }
        self.outputs.retain(|id, _| !removed.contains(id));
        // Restarting a replay-safe callback must not refund a spent attempt.
        let keep = |id: &String| !removed.contains(id) || (interrupted && *id == task);
        self.rounds.retain(|id, _| keep(id));
        self.retries.retain(|id, _| keep(id));
        if self
            .failure
            .as_ref()
            .is_some_and(|f| removed.contains(&f.task))
        {
            self.failure = None;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Expansion {
    pub id: String,
    pub tasks: Vec<Task>,
}

impl Workflow {
    pub fn install(
        &mut self,
        expansion: Expansion,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        let mut graph = self.definition.tasks.clone();
        let count = graph.len();
        let parent = graph
            .iter_mut()
            .find(|t| t.id == expansion.id && t.expand)
            .ok_or("unknown or duplicate expansion")?;
        let source = parent.dependencies[0].clone();
        let keys: BTreeSet<_> = expansion.tasks.iter().map(|t| &t.id).collect();
        if count + expansion.tasks.len() > MAX_TASKS
            || expansion.tasks.iter().any(|t| {
                t.dependencies
                    .iter()
                    .any(|dep| dep != &source && !keys.contains(dep))
            })
        {
            return Err("invalid expansion size or dependency scope");
        }
        let mut depth = 1;
        let mut ancestor = &expansion.id;
        for prior in self.expansions.iter().rev() {
            if prior.tasks.iter().any(|t| &t.id == ancestor) {
                ancestor = &prior.id;
                depth += 1;
            }
        }
        if depth > 16 {
            return Err("expansion nesting limit");
        }
        // Preserve existing indices (including active grants) and replace the
        // estimate with a zero-cost join. The manifest precedes every child.
        parent.expand = false;
        parent.weight = 0;
        parent
            .dependencies
            .extend(expansion.tasks.iter().map(|t| t.id.clone()));
        for mut task in expansion.tasks.clone() {
            if task.dependencies.is_empty() && !task.expand {
                task.dependencies.push(source.clone());
            }
            graph.push(task);
        }
        let (rebuilt, _) = Self::analyze(
            self.definition.priority,
            graph,
            self.definition.loops.clone(),
            lanes,
        )?;
        let old = std::mem::replace(&mut self.definition.tasks, rebuilt.definition.tasks);
        self.original.get_or_insert(old);
        self.validators = rebuilt.validators;
        self.tails = rebuilt.tails;
        self.expansions.push(expansion);
        Ok(())
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint {
            tasks: self
                .original
                .as_ref()
                .unwrap_or(&self.definition.tasks)
                .clone(),
            priority: self.definition.priority,
            loops: self.definition.loops.clone(),
            replay_safe: self.definition.replay_safe.clone(),
        }
    }

    pub fn prune_expansions(&mut self, lanes: &BTreeMap<String, u32>) -> Result<(), &'static str> {
        let Some(original) = self.original.take() else {
            return Ok(());
        };
        let (mut rebuilt, _) = Self::analyze(
            self.definition.priority,
            original,
            self.definition.loops.clone(),
            lanes,
        )?;
        for expansion in std::mem::take(&mut self.expansions) {
            if rebuilt
                .definition
                .tasks
                .iter()
                .any(|t| t.id == expansion.id && t.ready(&self.outputs))
            {
                rebuilt.install(expansion, lanes)?;
            }
        }
        rebuilt.definition.replay_safe = std::mem::take(&mut self.definition.replay_safe);
        rebuilt.outputs = std::mem::take(&mut self.outputs);
        rebuilt.failure = self.failure.take();
        rebuilt.rounds = std::mem::take(&mut self.rounds);
        rebuilt.retries = std::mem::take(&mut self.retries);
        *self = rebuilt;
        Ok(())
    }
}
