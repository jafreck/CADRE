//! Live graph structure, scheduling decisions and verification state.
use crate::schema::{self, Schema};
use crate::{Action, Bindings, Completion, PROCESS_LIMIT};
use jsonschema::Validator;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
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
/// at 60 seconds.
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

#[derive(Default)]
pub(super) struct Round {
    failed: u8,
    repair: Vec<CheckFailure>,
}

pub(super) type Rounds = BTreeMap<String, Round>;

pub(super) struct Definition {
    pub(super) tasks: Vec<Task>,
    pub(super) priority: i32,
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

impl Definition {
    pub(super) fn step<'a>(&'a self, task: &'a str, rounds: &'a Rounds) -> Step<'a> {
        let Some(policy) = self.loops.iter().find(|p| p.body == task) else {
            return Step {
                callback: task,
                iteration: None,
                role: Role::Task,
            };
        };
        let round = rounds.get(task);
        if let Some(last) = round.filter(|r| !r.repair.is_empty()) {
            Step {
                callback: &policy.repair,
                iteration: Some(last.failed),
                role: Role::Repair(&last.repair),
            }
        } else {
            Step {
                callback: task,
                iteration: Some(round.map_or(1, |r| r.failed + 1)),
                role: Role::Verify(policy.max_iterations),
            }
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CompletionMode {
    Native,
    Portable,
    Ignore,
}

pub(super) struct Workflow {
    pub definition: Definition,
    ids: BTreeMap<String, usize>,
    nodes: Vec<Node>,
    order: Vec<usize>,
    changed: BTreeSet<usize>,
    pub outputs: Bindings,
    pub rounds: Rounds,
    pub retries: BTreeMap<String, Retry>,
}

enum Kind {
    Leaf,
    Builder,
    Join(std::ops::Range<usize>),
}

struct Node {
    kind: Kind,
    parent_expansion: Option<usize>,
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
            definition: Definition {
                tasks: vec![],
                priority,
                loops,
            },
            nodes: vec![],
            ids: BTreeMap::new(),
            order: vec![],
            changed: BTreeSet::new(),
            outputs: BTreeMap::new(),
            rounds: Rounds::new(),
            retries: BTreeMap::new(),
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
                parent_expansion: parent,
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

    pub fn mode(&self, index: usize) -> CompletionMode {
        let task = &self.definition.tasks[index];
        if matches!(
            self.definition.step(&task.id, &self.rounds).role,
            Role::Repair(_)
        ) {
            CompletionMode::Ignore
        } else if task.output_schema.is_some() {
            CompletionMode::Portable
        } else {
            CompletionMode::Native
        }
    }

    pub fn retry(&mut self, index: usize, code: &str, retry_after_ms: Option<u32>) -> Option<u32> {
        let task = &self.definition.tasks[index];
        let policy = task.retry?;
        let mut feedback = self.retries.get(&task.id).cloned().unwrap_or_default();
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
        self.retries.insert(task.id.clone(), feedback);
        self.changed.insert(index);
        Some(delay_ms)
    }

    /// A blocking check schedules a repair instead of accepting a result.
    pub fn validate(
        &mut self,
        index: usize,
        output: Option<&Completion>,
        verification: Option<Verification>,
    ) -> Result<bool, &'static str> {
        let task = &self.definition.tasks[index].id;
        if let Role::Verify(bound) = self.definition.step(task, &self.rounds).role {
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
                let round = self.rounds.entry(task.clone()).or_default();
                round.failed += 1;
                if round.failed >= bound {
                    return Err("verification exhausted");
                }
                round.repair = failures;
                self.changed.insert(index);
                return Ok(false);
            }
        }
        if let Some(output) = output {
            schema::validate(&output.value, self.nodes[index].validator.as_ref())?;
        }
        Ok(true)
    }

    pub fn publish(&mut self, index: usize, invocation: u32) {
        let task = &self.definition.tasks[index].id;
        if let Some(round) = self.rounds.get_mut(task).filter(|r| !r.repair.is_empty()) {
            round.repair.clear();
            self.changed.insert(index);
        } else {
            self.outputs.insert(task.clone(), invocation);
            self.changed.extend(&self.nodes[index].next);
        }
    }

    pub fn completed(&self) -> bool {
        self.outputs.len() == self.definition.tasks.len()
    }

    fn children(&self, index: usize) -> std::ops::Range<usize> {
        let Kind::Join(children) = &self.nodes[index].kind else {
            unreachable!("not a join")
        };
        children.clone()
    }

    pub fn install(
        &mut self,
        expansion: &str,
        tasks: Vec<Task>,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        let parent = self
            .ids
            .get(expansion)
            .copied()
            .filter(|&i| matches!(self.nodes[i].kind, Kind::Builder))
            .ok_or("unknown or duplicate expansion")?;
        self.append(tasks, Some(parent), lanes)
    }

    pub fn parent_expansion(&self, index: usize) -> Option<&str> {
        self.nodes[index]
            .parent_expansion
            .map(|parent| self.definition.tasks[parent].id.as_str())
    }

    pub fn tail(&self, index: usize) -> u32 {
        self.nodes[index].tail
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
        last_ref: &mut u32,
        run: u32,
        actions: &mut Vec<(u32, Action)>,
    ) -> Option<String> {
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
                    (key.clone(), self.outputs[key])
                })
                .collect();
            *last_ref += 1;
            self.outputs
                .insert(self.definition.tasks[i].id.clone(), *last_ref);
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
        let i = self
            .changed
            .iter()
            .copied()
            .find(|&i| matches!(self.nodes[i].kind, Kind::Builder) && self.ready(i))?;
        let expansion = self.definition.tasks[i].id.clone();
        let source = &self.definition.tasks[self.nodes[i].deps[0]].id;
        actions.push((
            run,
            Action::Build {
                expansion: expansion.clone(),
                source: self.outputs[source],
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
