//! The graph and its transitions, independent of how progress is committed.
use crate::schema::{self, Schema};
use crate::{Action, Attempt, PROCESS_LIMIT, Recovery, Values};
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

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub task: String,
    pub message: String,
    #[serde(skip)]
    pub invocation: Option<u32>,
}

#[derive(Debug, Copy, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CompletionMode {
    Native,
    Portable,
    Metadata,
}

pub(super) enum Resume {
    Continue,
    Commit,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Acceptance {
    Ephemeral,
    Durable,
    Receipt,
}

pub(super) struct Workflow {
    pub definition: Fingerprint,
    roots: usize,
    ids: BTreeMap<String, usize>,
    nodes: Vec<Node>,
    order: Vec<usize>,
    expansions: Vec<usize>,
    // Nodes to reconsider after the next commit barrier, not another grant queue.
    changed: BTreeSet<usize>,
    pub outputs: BTreeMap<String, Output>,
    pub rounds: Rounds,
    pub retries: BTreeMap<String, RetryState>,
    pub failure: Option<Failure>,
}

enum Kind {
    Leaf,
    Builder,
    Join(std::ops::Range<usize>),
}

struct Node {
    kind: Kind,
    deps: Vec<usize>,
    next: Vec<usize>,
    depth: u8,
    tail: u32,
    validator: Option<Validator>,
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
        let mut workflow = Self {
            roots: tasks.len(),
            definition: Fingerprint {
                tasks: vec![],
                priority,
                loops,
                replay_safe: BTreeSet::new(),
            },
            nodes: vec![],
            ids: BTreeMap::new(),
            order: vec![],
            expansions: vec![],
            changed: BTreeSet::new(),
            outputs: BTreeMap::new(),
            rounds: Rounds::new(),
            retries: BTreeMap::new(),
            failure: None,
        };
        workflow.append(tasks, None, lanes)?;
        let mut bodies = BTreeSet::new();
        let mut repairs = BTreeSet::new();
        for policy in &workflow.definition.loops {
            if !(1..=MAX_ITERATIONS).contains(&policy.max_iterations)
                || !workflow.ids.contains_key(&policy.body)
                || !bodies.insert(&policy.body)
                || workflow.ids.contains_key(&policy.repair)
                || !repairs.insert(&policy.repair)
                || !valid_id(&policy.repair)
            {
                return Err("invalid verification loop, bound or callback identity");
            }
        }
        let order = workflow
            .order
            .iter()
            .map(|&i| workflow.definition.tasks[i].id.clone())
            .collect();
        Ok((workflow, order))
    }

    // Only the new segment competes for grants. Its manifest and ancestors
    // have completed, but the full path through them must still fit in u32.
    fn check_expanded_path(&self, source: usize, tail: u32) -> Result<(), &'static str> {
        let upper = self
            .definition
            .tasks
            .iter()
            .map(|t| u64::from(t.weight))
            .sum::<u64>();
        if upper + u64::from(tail) <= u64::from(u32::MAX) {
            return Ok(());
        }
        let mut prefix = vec![0_u64; self.nodes.len()];
        for &i in &self.order {
            let node = &self.nodes[i];
            prefix[i] = node.deps.iter().map(|&dep| prefix[dep]).max().unwrap_or(0);
            if !matches!(node.kind, Kind::Join(_)) {
                prefix[i] += u64::from(self.definition.tasks[i].weight);
            }
            if i == source {
                break;
            }
        }
        u32::try_from(prefix[source] + u64::from(tail))
            .map(|_| ())
            .map_err(|_| "critical path weight overflow")
    }

    // A child segment may depend only on its manifest and its own members.
    // Validate it in isolation before changing the existing graph or grants.
    fn append(
        &mut self,
        tasks: Vec<Task>,
        parent: Option<usize>,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        let start = self.nodes.len();
        let end = start + tasks.len();
        let depth = parent.map_or(0, |p| self.nodes[p].depth + 1);
        if end > MAX_TASKS || depth > 16 {
            return Err("expansion limit exceeded");
        }
        let source = parent.map(|p| self.nodes[p].deps[0]);
        let loops = &self.definition.loops;
        let mut ids = BTreeMap::new();
        let mut nodes = Vec::with_capacity(tasks.len());
        for (pos, task) in tasks.iter().enumerate() {
            if !(1..=64).contains(&task.id.len())
                || self.ids.contains_key(&task.id)
                || ids.insert(task.id.clone(), start + pos).is_some()
                || loops.iter().any(|l| l.repair == task.id)
            {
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
            nodes.push(Node {
                kind: if task.expand {
                    Kind::Builder
                } else {
                    Kind::Leaf
                },
                deps: vec![],
                next: vec![],
                depth,
                tail: 0,
                validator: task
                    .output_schema
                    .as_ref()
                    .map(Schema::compile)
                    .transpose()?,
            });
        }
        let mut counts = vec![0usize; tasks.len()];
        let mut roots = BTreeSet::new();
        for (i, task) in tasks.iter().enumerate() {
            let mut deps = BTreeSet::new();
            for dependency in &task.dependencies {
                let index = ids
                    .get(dependency)
                    .copied()
                    .or_else(|| source.filter(|&s| self.definition.tasks[s].id == *dependency))
                    .ok_or("unknown or duplicate dependency")?;
                if !deps.insert(index) {
                    return Err("unknown or duplicate dependency");
                }
                if index >= start {
                    counts[i] += 1;
                    nodes[index - start].next.push(start + i);
                }
            }
            if counts[i] == 0 {
                roots.insert(i);
                deps.extend(source);
            }
            nodes[i].deps = deps.into_iter().collect();
        }
        let mut order = Vec::new();
        while let Some(i) = roots.pop_first() {
            order.push(start + i);
            for &child in &nodes[i].next {
                counts[child - start] -= 1;
                if counts[child - start] == 0 {
                    roots.insert(child - start);
                }
            }
        }
        if order.len() != tasks.len() {
            return Err("dependency cycle");
        }
        let downstream = parent.map_or(0, |p| self.nodes[p].tail - self.definition.tasks[p].weight);
        for &index in order.iter().rev() {
            let i = index - start;
            let tail = nodes[i]
                .next
                .iter()
                .map(|&child| nodes[child - start].tail)
                .max()
                .unwrap_or(downstream);
            nodes[i].tail = tasks[i]
                .weight
                .checked_add(tail)
                .ok_or("critical path weight overflow")?;
        }
        if let (Some(parent), Some(source)) = (parent, source) {
            self.check_expanded_path(
                source,
                nodes.iter().map(|n| n.tail).max().unwrap_or(downstream),
            )?;
            let at = self.order.iter().position(|&i| i == parent).unwrap();
            self.nodes[parent].tail = downstream;
            for (i, node) in nodes.iter_mut().enumerate() {
                if node.deps.contains(&source) {
                    self.nodes[source].next.push(start + i);
                }
                node.next.push(parent);
            }
            self.nodes[parent].kind = Kind::Join(start..end);
            self.nodes[parent].deps.extend(start..end);
            self.expansions.push(parent);
            self.changed.insert(parent);
            self.order.splice(at..at, order);
        } else {
            self.order = order;
        }
        self.changed.extend(start..end);
        self.ids.append(&mut ids);
        self.definition.tasks.extend(tasks);
        self.nodes.extend(nodes);
        Ok(())
    }

    pub fn validate_output(&self, task: &str, value: &Value) -> Result<(), &'static str> {
        schema::validate(value, self.nodes[self.ids[task]].validator.as_ref())
    }

    pub fn mode(&self, index: usize, durable: bool) -> CompletionMode {
        let task = &self.definition.tasks[index];
        if matches!(
            self.definition.step(&task.id, &self.rounds).role,
            Role::Repair(_)
        ) {
            CompletionMode::Metadata
        } else if durable || task.output_schema.is_some() {
            CompletionMode::Portable
        } else {
            CompletionMode::Native
        }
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
        self.changed.insert(index);
        Some(delay_ms)
    }

    pub fn complete(
        &mut self,
        task: &str,
        mut output: Output,
        verification: Option<Verification>,
        acceptance: Acceptance,
    ) -> Result<(), &'static str> {
        let role = self.definition.step(task, &self.rounds).role;
        if acceptance == Acceptance::Receipt
            && !matches!(role, Role::Task)
            && verification
                .as_ref()
                .is_some_and(|v| !v.failures.is_empty())
        {
            return Err("verification not complete");
        }
        match role {
            Role::Task => {}
            Role::Repair(_) => {
                self.rounds
                    .get_mut(task)
                    .and_then(|history| history.last_mut())
                    .expect("a repair follows a failed round")
                    .repaired = true;
                self.changed.insert(self.ids[task]);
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
                    self.changed.insert(self.ids[task]);
                    return Ok(());
                }
            }
        }
        if let Some(value) = &output.value {
            self.validate_output(task, value)?;
        }
        if acceptance == Acceptance::Ephemeral {
            output.value = None;
        }
        self.outputs.insert(task.to_owned(), output);
        self.changed.extend(&self.nodes[self.ids[task]].next);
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
            | Recovery::Invalidate { revision, .. } => *revision,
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
                    self.complete(
                        &attempt.task,
                        Output::restored(value),
                        None,
                        Acceptance::Durable,
                    )?;
                } else if interrupted.is_empty() && self.failure.is_none() {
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
        }
        Ok(Resume::Commit)
    }

    fn invalidate(&mut self, task: String, interrupted: bool) -> Result<(), &'static str> {
        let root = *self.ids.get(&task).ok_or("unknown invalidation target")?;
        let mut removed = BTreeSet::new();
        let mut work = vec![root];
        // Explicitly invalidating a composite drops its subtree. Recomputing
        // a join because one child changed must preserve the other children.
        for &parent in &self.expansions {
            if work.contains(&parent) {
                work.extend(self.children(parent));
            }
        }
        while let Some(i) = work.pop() {
            if removed.insert(self.definition.tasks[i].id.clone()) {
                work.extend(&self.nodes[i].next);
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
    fn children(&self, index: usize) -> std::ops::Range<usize> {
        let Kind::Join(children) = &self.nodes[index].kind else {
            unreachable!("not a join")
        };
        children.clone()
    }

    pub fn expansion_count(&self) -> usize {
        self.expansions.len()
    }

    pub fn is_expansion(&self, id: &str) -> bool {
        self.definition.tasks[self.ids[id]].expand
    }

    pub fn matches_expansion(&self, index: usize, expansion: &Expansion) -> bool {
        let parent = self.expansions[index];
        self.definition.tasks[parent].id == expansion.id
            && self.definition.tasks[self.children(parent)] == expansion.tasks
    }

    pub fn expansions(&self) -> Vec<Expansion> {
        self.expansions
            .iter()
            .map(|&i| Expansion {
                id: self.definition.tasks[i].id.clone(),
                tasks: self.definition.tasks[self.children(i)].to_vec(),
            })
            .collect()
    }

    pub fn install(
        &mut self,
        expansion: Expansion,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        let parent = self
            .ids
            .get(&expansion.id)
            .copied()
            .filter(|&i| matches!(self.nodes[i].kind, Kind::Builder))
            .ok_or("unknown or duplicate expansion")?;
        self.append(expansion.tasks, Some(parent), lanes)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint {
            tasks: self.definition.tasks[..self.roots].to_vec(),
            priority: self.definition.priority,
            loops: self.definition.loops.clone(),
            replay_safe: self.definition.replay_safe.clone(),
        }
    }

    pub fn prune_expansions(&mut self, lanes: &BTreeMap<String, u32>) -> Result<(), &'static str> {
        let done = self.completed_indices_from(|key| self.outputs.contains_key(key));
        if self
            .expansions
            .iter()
            .all(|&p| done.contains(&self.nodes[p].deps[0]))
        {
            return Ok(());
        }
        let retained: Vec<_> = self
            .expansions()
            .into_iter()
            .zip(&self.expansions)
            .filter_map(|(e, &i)| done.contains(&self.nodes[i].deps[0]).then_some(e))
            .collect();
        let mut root = std::mem::take(&mut self.definition.tasks);
        root.truncate(self.roots);
        self.nodes.clear();
        self.order.clear();
        self.expansions.clear();
        self.changed.clear();
        self.ids.clear();
        self.append(root, None, lanes)?;
        for expansion in retained {
            self.install(expansion, lanes)?;
        }
        Ok(())
    }

    pub fn tail(&self, index: usize) -> u32 {
        self.nodes[index].tail
    }

    fn completed_indices_from(&self, has: impl Fn(&str) -> bool) -> BTreeSet<usize> {
        let mut done = BTreeSet::new();
        for &index in &self.order {
            let node = &self.nodes[index];
            if match node.kind {
                Kind::Leaf => has(&self.definition.tasks[index].id),
                Kind::Join(_) => node.deps.iter().all(|i| done.contains(i)),
                Kind::Builder => false,
            } {
                done.insert(index);
            }
        }
        done
    }

    pub fn completed_indices(&self, outputs: &Values) -> BTreeSet<usize> {
        self.completed_indices_from(|key| outputs.contains_key(key))
    }

    pub fn ready_leaf(&self, id: &str, done: &BTreeSet<usize>) -> bool {
        self.ids.get(id).is_some_and(|&i| {
            matches!(self.nodes[i].kind, Kind::Leaf)
                && self.nodes[i].deps.iter().all(|dep| done.contains(dep))
        })
    }

    pub fn ready_builder(&self, id: &str, done: &BTreeSet<usize>) -> bool {
        self.ids.get(id).is_some_and(|&i| {
            matches!(self.nodes[i].kind, Kind::Builder) && done.contains(&self.nodes[i].deps[0])
        })
    }

    pub fn manifest_ready(&self, id: &str, outputs: &Values) -> bool {
        self.ready_builder(id, &self.completed_indices(outputs))
    }

    fn ready(&self, i: usize) -> bool {
        !self.outputs.contains_key(&self.definition.tasks[i].id)
            && self.nodes[i]
                .deps
                .iter()
                .all(|&dep| self.outputs.contains_key(&self.definition.tasks[dep].id))
    }

    pub fn advance_controls(
        &mut self,
        registered: usize,
        last_ref: &mut u32,
        run: u32,
        actions: &mut Vec<(u32, Action)>,
    ) -> Option<String> {
        // Joins never acquire a grant or duplicate a portable value. On
        // restore they use the same reference assembly as a live completion.
        while let Some(i) = self
            .changed
            .iter()
            .copied()
            .find(|&i| matches!(self.nodes[i].kind, Kind::Join(_)) && self.ready(i))
        {
            let entries = self
                .children(i)
                .map(|child| {
                    let key = &self.definition.tasks[child].id;
                    (key.clone(), self.outputs[key].reference.unwrap())
                })
                .collect();
            *last_ref += 1;
            self.outputs.insert(
                self.definition.tasks[i].id.clone(),
                Output {
                    reference: Some(*last_ref),
                    value: None,
                },
            );
            self.changed.remove(&i);
            self.changed.extend(&self.nodes[i].next);
            actions.push((
                run,
                Action::Assemble {
                    reference: *last_ref,
                    entries,
                },
            ));
        }
        let i = self.expansions.get(registered).copied().or_else(|| {
            self.changed
                .iter()
                .copied()
                .find(|&i| matches!(self.nodes[i].kind, Kind::Builder) && self.ready(i))
        })?;
        let expansion = self.definition.tasks[i].id.clone();
        let source = &self.definition.tasks[self.nodes[i].deps[0]].id;
        actions.push((
            run,
            Action::Build {
                expansion: expansion.clone(),
                source: self.outputs[source].reference.unwrap(),
            },
        ));
        Some(expansion)
    }

    pub fn enqueue(&mut self, run: u32, ready: &mut Vec<(u32, usize)>) {
        for index in std::mem::take(&mut self.changed) {
            if matches!(self.nodes[index].kind, Kind::Leaf) && self.ready(index) {
                ready.push((run, index));
            }
        }
    }
}
