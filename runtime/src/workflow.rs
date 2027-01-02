//! Live graph structure, scheduling decisions and verification state.
use crate::schema::{self, Schema};
use crate::{Action, Bindings, Completion, Limits};
use jsonschema::Validator;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default graph budget, including generated tasks and discarded rounds.
pub const MAX_TASKS: usize = 65_536;
/// Maximum body executions, including the initial verification.
pub const MAX_ITERATIONS: u32 = u32::MAX - 1; // Final decision uses completed + 1.
/// Per retry category, not a combined budget.
pub const MAX_RETRIES: u32 = u32::MAX;
/// Commands and policy checks combined, independent of process capacity.
pub const MAX_CHECKS: usize = u8::MAX as usize + 1;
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
    #[serde(default)]
    pub scoped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<Control>,
    #[serde(default = "default_lane")]
    pub lane: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Schema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Control {
    Branch,
    Loop {
        max_iterations: u32,
        require_convergence: bool,
        recover: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Decision {
    Run,
    Skip,
    While,
    Until,
    Continue,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    Selected,
    Skip,
    While,
    Until,
    Exhausted,
}

/// Authorizes fresh callback grants, not implicit agent launches. The delay
/// plus any rate-limit hint is capped at 60 seconds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetryPolicy {
    pub infrastructure: u32,
    pub corrections: u32,
    pub delay_ms: u32,
}

/// Last retryable failure and cumulative budgets consumed by this task.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    pub code: String,
    pub infrastructure: u32,
    pub corrections: u32,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_lane: Option<String>,
    pub max_iterations: u32,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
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
struct Round {
    completed: u32,
    recovery: Option<Recovery>,
    previous: Option<Bindings>,
}

enum Recovery {
    Callback(u32),
    Verification(Vec<CheckFailure>),
}

impl Round {
    fn iteration(&self) -> u32 {
        self.completed + 1
    }

    fn recover(&mut self, bound: u32, cause: Recovery) -> bool {
        if self.recovery.is_some() || self.iteration() >= bound {
            return false;
        }
        self.recovery = Some(cause);
        true
    }

    fn advance(&mut self, outputs: Option<Bindings>) {
        self.completed += 1;
        self.previous = if self.recovery.take().is_none() {
            outputs
        } else {
            None
        };
    }
}

pub(super) struct Definition {
    pub(super) tasks: Vec<Task>,
    pub(super) priority: i32,
}

pub(super) fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && !s.trim().is_empty()
}

fn valid_failures(failures: &[CheckFailure], processes: u32) -> bool {
    failures.len() <= MAX_CHECKS
        && failures.iter().all(|f| {
            valid_id(&f.reason)
                && match &f.policy {
                    Some(name) => valid_id(name) && f.log.is_none(),
                    None => {
                        u32::from(f.index) < processes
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
    pub iteration: u32,
    pub failures: &'a [CheckFailure],
}

impl Workflow {
    pub(super) fn lane(&self, index: usize) -> &str {
        let node = &self.nodes[index];
        if let Some(lane) = node
            .verification
            .as_ref()
            .and_then(|v| v.repair_lane.as_deref())
            && node.round.recovery.is_some()
        {
            return lane;
        }
        &self.definition.tasks[index].lane
    }

    pub(super) fn step(&self, index: usize) -> Step<'_> {
        let node = &self.nodes[index];
        let task = &self.definition.tasks[index].id;
        if let (Some(policy), Some(Recovery::Verification(failures))) =
            (&node.verification, &node.round.recovery)
        {
            Step {
                callback: &policy.repair,
                iteration: node.round.iteration(),
                failures,
            }
        } else {
            Step {
                callback: task,
                iteration: if node.verification.is_some() {
                    node.round.iteration()
                } else {
                    node.iteration
                },
                failures: &[],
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
    limits: Limits,
    ids: BTreeSet<(u32, String)>,
    nodes: Vec<Node>,
    unfinished: usize,
    order: Vec<usize>,
    total_weight: u64,
    changed: BTreeSet<usize>,
    building: Option<usize>,
    last_scope: u32,
}

#[derive(Clone)]
enum Kind {
    Leaf,
    Builder,
    Join(std::ops::Range<usize>),
    Resolve(Reason),
}

struct Node {
    kind: Kind,
    parent: Option<usize>,
    scope: u32,
    iteration: u32,
    round: Round,
    verification: Option<Box<VerificationLoop>>,
    retry: Option<Retry>,
    output: Option<u32>,
    retired: bool,
    bindings: Vec<usize>,
    deps: Vec<usize>,
    remaining: usize,
    next: Vec<usize>,
    depth: u32,
    tail: u32,
    validator: Option<Validator>,
}

impl Workflow {
    pub fn analyze(
        priority: i32,
        tasks: Vec<Task>,
        loops: Vec<VerificationLoop>,
        lanes: &BTreeMap<String, u32>,
        limits: Limits,
    ) -> Result<Self, &'static str> {
        if tasks.is_empty() || tasks.len() > limits.max_tasks as usize {
            return Err("expected a nonempty graph within maxTasks");
        }
        let mut workflow = Self {
            limits,
            definition: Definition {
                tasks: vec![],
                priority,
            },
            nodes: vec![],
            unfinished: 0,
            ids: BTreeSet::new(),
            order: vec![],
            total_weight: 0,
            changed: BTreeSet::new(),
            building: None,
            last_scope: 0,
        };
        workflow.append(tasks, None, lanes)?;
        if loops.is_empty() {
            return Ok(workflow);
        }
        let mut bodies: BTreeMap<_, _> = workflow
            .definition
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| !task.expand && task.control.is_none() && task.retry.is_none())
            .map(|(index, task)| (task.id.as_str(), index))
            .collect();
        for policy in loops {
            if policy
                .repair_lane
                .as_ref()
                .is_some_and(|lane| lane != "default" && !lanes.contains_key(lane))
            {
                return Err("unknown repair lane");
            }
            if !(1..=MAX_ITERATIONS).contains(&policy.max_iterations)
                || !valid_id(&policy.repair)
                || !workflow.ids.insert((0, policy.repair.clone()))
            {
                return Err("invalid verification loop, bound or callback identity");
            }
            let index = bodies
                .remove(policy.body.as_str())
                .ok_or("invalid or duplicate verification body")?;
            workflow.nodes[index].verification = Some(Box::new(policy));
        }
        Ok(workflow)
    }

    pub fn order(&self) -> Vec<String> {
        self.order
            .iter()
            .map(|&i| self.definition.tasks[i].id.clone())
            .collect()
    }

    // Only the new segment competes for grants. Its manifest and ancestors
    // have completed, but the full path through them must still fit in u32.
    fn check_expanded_path(&self, parent: usize, tail: u32) -> Result<(), &'static str> {
        if self.total_weight + u64::from(tail) <= u64::from(u32::MAX) {
            return Ok(());
        }
        let mut prefix = vec![0_u64; self.nodes.len()];
        for &i in &self.order {
            let node = &self.nodes[i];
            prefix[i] = node.deps.iter().map(|&dep| prefix[dep]).max().unwrap_or(0);
            if i == parent {
                break;
            }
            if matches!(node.kind, Kind::Leaf) {
                prefix[i] += u64::from(self.definition.tasks[i].weight);
            }
        }
        u32::try_from(prefix[parent] + u64::from(tail))
            .map(|_| ())
            .map_err(|_| "critical path weight overflow")
    }

    // A child segment may depend only on its manifest and its own members.
    // Validate it in isolation before changing the existing graph or grants.
    fn append(
        &mut self,
        mut tasks: Vec<Task>,
        parent: Option<usize>,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        let start = self.nodes.len();
        if tasks.len() > self.limits.max_tasks as usize - start
            || parent.is_some_and(|p| self.nodes[p].depth >= self.limits.max_depth)
        {
            return Err("expansion limit exceeded");
        }
        let end = start + tasks.len();
        let depth = parent.map_or(0, |p| self.nodes[p].depth + 1);
        let scope = parent.map_or(0, |p| self.child_scope(p));
        if let Some(map) = parent
            .map(|p| &self.definition.tasks[p])
            .filter(|t| t.scoped)
        {
            for item in &mut tasks {
                item.lane.clone_from(&map.lane);
                item.weight = map.weight;
                item.retry = map.retry;
            }
        }
        let iteration = parent.map_or(1, |p| match self.definition.tasks[p].control {
            Some(Control::Loop { .. }) => self.nodes[p].round.iteration(),
            _ => self.nodes[p].iteration,
        });
        let inputs = parent.map_or(&[][..], |p| {
            let bindings = self.nodes[p].bindings.as_slice();
            if self.definition.tasks[p].expand {
                &bindings[..1]
            } else {
                bindings
            }
        });
        let inherited = |id: &str| {
            inputs
                .iter()
                .copied()
                .find(|&i| self.definition.tasks[i].id == id)
        };
        let mut ids = BTreeMap::new();
        let mut nodes = Vec::with_capacity(tasks.len());
        for (pos, task) in tasks.iter().enumerate() {
            if !(1..=64).contains(&task.id.len())
                || self.ids.contains(&(scope, task.id.clone()))
                || inherited(&task.id).is_some()
                || ids.insert(task.id.clone(), start + pos).is_some()
            {
                return Err("task IDs must be unique and 1 to 64 bytes");
            }
            if task.lane != "default" && !lanes.contains_key(&task.lane) {
                return Err("unknown task lane");
            }
            if (task.expand || task.control.is_some()) && !task.scoped && task.lane != "default" {
                return Err("assign lanes to callbacks, not builders");
            }
            if task.scoped && !task.expand
                || task.control.is_some() && (task.expand || task.output_schema.is_some())
                || matches!(task.control, Some(Control::Loop { max_iterations, .. }) if !(1..=MAX_ITERATIONS).contains(&max_iterations))
            {
                return Err("invalid control task or iteration bound");
            }
            if let Some(policy) = task.retry
                && (task.expand && !task.scoped
                    || task.control.is_some()
                    || policy.delay_ms > MAX_DELAY_MS)
            {
                return Err("invalid callback retry policy or bound");
            }
            if task.expand && (task.dependencies.is_empty() || task.output_schema.is_some()) {
                return Err("an expansion requires a manifest task");
            }
            nodes.push(Node {
                parent,
                scope,
                iteration,
                round: Round::default(),
                verification: None,
                retry: None,
                output: None,
                retired: false,
                bindings: vec![],
                kind: if task.expand || task.control.is_some() {
                    Kind::Builder
                } else {
                    Kind::Leaf
                },
                deps: vec![],
                remaining: 0,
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
                    .or_else(|| inherited(dependency))
                    .ok_or("unknown or duplicate dependency")?;
                if !deps.insert(index) {
                    return Err("unknown or duplicate dependency");
                }
                nodes[i].bindings.push(index);
                if index >= start {
                    counts[i] += 1;
                    nodes[index - start].next.push(start + i);
                }
            }
            if counts[i] == 0 {
                roots.insert(i);
                if let Some(p) = parent {
                    deps.extend(self.nodes[p].deps.iter().copied());
                }
            }
            nodes[i].deps = deps.into_iter().collect();
            nodes[i].remaining = counts[i];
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
        let downstream = parent.map_or(0, |p| self.nodes[p].tail);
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
        let imports: Vec<_> = inputs
            .iter()
            .map(|&i| (scope, self.definition.tasks[i].id.clone()))
            .collect();
        if let Some(parent) = parent {
            self.check_expanded_path(
                parent,
                nodes.iter().map(|n| n.tail).max().unwrap_or(downstream),
            )?;
            let at = self.order.iter().rposition(|&i| i == parent).unwrap();
            for node in &mut nodes {
                node.next.push(parent);
            }
            self.nodes[parent].kind = Kind::Join(start..end);
            self.nodes[parent].remaining = tasks.len();
            // The new roots already depend on the preceding round. Retaining
            // every prior round here would copy a growing history into each root.
            if start != end {
                self.nodes[parent].deps = (start..end).collect();
            }
            self.changed.insert(parent);
            self.order.splice(at..at, order);
        } else {
            self.order = order;
        }
        self.changed.extend(start..end);
        self.ids.extend(imports);
        self.ids.extend(ids.into_keys().map(|id| (scope, id)));
        self.total_weight += tasks.iter().map(|task| u64::from(task.weight)).sum::<u64>();
        self.definition.tasks.extend(tasks);
        self.unfinished += nodes.len();
        self.nodes.extend(nodes);
        Ok(())
    }

    pub fn mode(&self, index: usize) -> CompletionMode {
        let task = &self.definition.tasks[index];
        if matches!(
            self.nodes[index].round.recovery,
            Some(Recovery::Verification(_))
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
        let mut feedback = self.nodes[index].retry.clone().unwrap_or_default();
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
        self.nodes[index].retry = Some(feedback);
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
        let node = &mut self.nodes[index];
        if let Some(policy) = &node.verification
            && node.round.recovery.is_none()
        {
            let Verification {
                failures,
                advisories,
                error_code,
                ..
            } = verification.ok_or("verification requires a check report")?;
            if let Some(error) = error_code {
                return Err(error);
            }
            if !valid_failures(&failures, self.limits.max_processes)
                || !valid_failures(&advisories, self.limits.max_processes)
            {
                return Err("invalid check failures");
            }
            if !failures.is_empty() {
                if !node
                    .round
                    .recover(policy.max_iterations, Recovery::Verification(failures))
                {
                    return Err("verification exhausted");
                }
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
        let round = &mut self.nodes[index].round;
        if matches!(round.recovery, Some(Recovery::Verification(_))) {
            round.advance(None);
            self.changed.insert(index);
        } else {
            self.nodes[index].output = Some(invocation);
            self.unfinished -= 1;
            for next in std::mem::take(&mut self.nodes[index].next) {
                self.nodes[next].remaining -= 1;
                if self.nodes[next].remaining == 0 {
                    self.changed.insert(next);
                }
            }
        }
    }

    pub fn completed(&self) -> bool {
        self.unfinished == 0
    }

    pub fn outputs(&self) -> Bindings {
        self.entries((0..self.nodes.len()).filter(|&i| self.nodes[i].scope == 0))
    }

    pub fn bindings(&self, index: usize) -> Bindings {
        self.entries(self.nodes[index].bindings.iter().copied())
    }

    fn entries(&self, indices: impl Iterator<Item = usize>) -> Bindings {
        indices
            .map(|i| {
                (
                    self.definition.tasks[i].id.clone(),
                    self.nodes[i].output.unwrap(),
                )
            })
            .collect()
    }

    pub fn scope(&self, index: usize) -> Option<u32> {
        let scope = self.nodes[index].scope;
        (scope != 0).then_some(scope)
    }

    fn child_scope(&self, index: usize) -> u32 {
        let task = &self.definition.tasks[index];
        if task.scoped || task.control.is_some() {
            self.last_scope
        } else {
            self.nodes[index].scope
        }
    }

    pub fn pending_build(&self) -> Option<(&str, u32)> {
        self.building
            .map(|i| (self.definition.tasks[i].id.as_str(), self.child_scope(i)))
    }

    pub fn feedback(&self, index: usize) -> Option<Retry> {
        self.nodes[index].retry.clone()
    }

    pub fn retired(&self, index: usize) -> bool {
        self.nodes[index].retired
    }

    pub fn recovery(&self, index: usize) -> Option<crate::RecoveryCallback> {
        let parent = self.nodes[index].parent?;
        let node = &self.nodes[parent];
        let Recovery::Callback(failure) = node.round.recovery.as_ref()? else {
            return None;
        };
        Some(crate::RecoveryCallback {
            scope: node.scope,
            task: self.definition.tasks[parent].id.clone(),
            failure: *failure,
        })
    }

    // Retire the failed body as a unit. Its remaining grants must drain before
    // a recovery callback may run; unrelated branches keep their outputs.
    pub fn recover(&mut self, index: usize, invocation: u32) -> bool {
        let mut ancestor = self.nodes[index].parent;
        while let Some(p) = ancestor {
            if let Some(Control::Loop {
                max_iterations,
                recover: true,
                ..
            }) = self.definition.tasks[p].control
                && self.nodes[p]
                    .round
                    .recover(max_iterations, Recovery::Callback(invocation))
            {
                let Kind::Join(children) = self.nodes[p].kind.clone() else {
                    unreachable!("active child without a join");
                };
                self.nodes[p].deps.retain(|i| !children.contains(i));
                self.nodes[p].remaining = 0;
                for i in children.start..self.nodes.len() {
                    if children.contains(&i)
                        || self.nodes[i]
                            .parent
                            .is_some_and(|parent| self.nodes[parent].retired)
                    {
                        if !self.nodes[i].retired && self.nodes[i].output.is_none() {
                            self.unfinished -= 1;
                        }
                        self.nodes[i].retired = true;
                        self.changed.remove(&i);
                    }
                }
                self.nodes[p].kind = Kind::Builder;
                self.changed.insert(p);
                return true;
            }
            ancestor = self.nodes[p].parent;
        }
        false
    }

    pub fn install(
        &mut self,
        decision: Option<Decision>,
        tasks: Vec<Task>,
        failed: bool,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        let parent = self
            .building
            .take()
            .ok_or("unknown or duplicate expansion")?;
        if self.retired(parent) {
            return Ok(());
        }
        if failed {
            return Err(if self.definition.tasks[parent].control.is_some() {
                "control builder failed"
            } else {
                "expansion builder failed"
            });
        }
        let round = &mut self.nodes[parent].round;
        let reason = match (self.definition.tasks[parent].control, decision) {
            (None, None) | (Some(Control::Branch), Some(Decision::Run)) => None,
            (Some(Control::Branch), Some(Decision::Skip)) => Some(Reason::Skip),
            (
                Some(Control::Loop {
                    max_iterations,
                    require_convergence,
                    ..
                }),
                Some(choice),
            ) if round.previous.is_some() => {
                if !tasks.is_empty() {
                    return Err("postcondition cannot create children");
                }
                match choice {
                    Decision::Until => Some(Reason::Until),
                    Decision::Continue if round.completed < max_iterations => {
                        round.previous = None;
                        return Ok(());
                    }
                    Decision::Continue if require_convergence => return Err("loop exhausted"),
                    Decision::Continue => Some(Reason::Exhausted),
                    _ => return Err("expected a postcondition result"),
                }
            }
            (Some(Control::Loop { .. }), Some(Decision::Run)) => None,
            (Some(Control::Loop { .. }), Some(Decision::While)) => Some(Reason::While),
            _ => return Err("invalid control decision"),
        };
        if let Some(reason) = reason {
            if !tasks.is_empty() {
                return Err("terminal decision cannot create children");
            }
            self.nodes[parent].kind = Kind::Resolve(reason);
            self.changed.insert(parent);
            Ok(())
        } else {
            self.append(tasks, Some(parent), lanes)
        }
    }

    pub fn parent_expansion(&self, index: usize) -> Option<&str> {
        self.nodes[index]
            .parent
            .filter(|&p| self.definition.tasks[p].expand)
            .map(|parent| self.definition.tasks[parent].id.as_str())
    }

    pub fn tail(&self, index: usize) -> u32 {
        self.nodes[index].tail
    }

    fn ready(&self, i: usize) -> bool {
        !self.nodes[i].retired && self.nodes[i].output.is_none() && self.nodes[i].remaining == 0
    }

    pub fn advance_controls(
        &mut self,
        last_ref: &mut u32,
        run: u32,
        actions: &mut Vec<(u32, Action)>,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        while let Some(i) = self.changed.iter().copied().find(|&i| {
            matches!(self.nodes[i].kind, Kind::Join(_) | Kind::Resolve(_)) && self.ready(i)
        }) {
            let task = &self.definition.tasks[i];
            let (entries, reason) = match &self.nodes[i].kind {
                Kind::Resolve(reason) => (Bindings::new(), Some(*reason)),
                Kind::Join(children) => {
                    let entries = self.entries(children.clone());
                    if matches!(task.control, Some(Control::Loop { .. })) {
                        let node = &mut self.nodes[i];
                        node.round.advance(Some(entries));
                        node.kind = Kind::Builder;
                        continue;
                    }
                    (entries, task.control.map(|_| Reason::Selected))
                }
                _ => unreachable!(),
            };
            *last_ref = last_ref
                .checked_add(1)
                .ok_or("session invocation IDs exhausted")?;
            let action = if let Some(reason) = reason {
                Action::Resolved {
                    task: task.id.clone(),
                    scope: self.nodes[i].scope,
                    reference: *last_ref,
                    entries,
                    reason,
                }
            } else {
                Action::Assemble {
                    expansion: task.id.clone(),
                    scope: self.scope(i),
                    reference: *last_ref,
                    entries,
                }
            };
            self.changed.remove(&i);
            self.publish(i, *last_ref);
            actions.push((run, action));
        }
        while let Some(i) = self
            .changed
            .iter()
            .copied()
            .find(|&i| matches!(self.nodes[i].kind, Kind::Builder) && self.ready(i))
        {
            let task = &self.definition.tasks[i];
            if task.scoped || task.control.is_some() {
                self.last_scope = self
                    .last_scope
                    .checked_add(1)
                    .ok_or("run scope IDs exhausted")?;
            }
            let node = &mut self.nodes[i];
            if node.round.recovery.is_some() {
                let mut id = "recover".to_owned();
                let mut suffix = 0;
                while task.dependencies.contains(&id) {
                    suffix += 1;
                    id = format!("recover{suffix}");
                }
                let recovery = Task {
                    id,
                    dependencies: task.dependencies.clone(),
                    expand: false,
                    scoped: false,
                    control: None,
                    lane: default_lane(),
                    weight: default_weight(),
                    output_schema: None,
                    retry: None,
                };
                self.append(vec![recovery], Some(i), lanes)?;
                continue;
            }
            self.building = Some(i);
            if node.round.completed == 0 {
                node.tail -= task.weight;
            }
            let node = &self.nodes[i];
            let action = if task.control.is_some() {
                Action::Decide {
                    task: task.id.clone(),
                    scope: node.scope,
                    child_scope: self.last_scope,
                    iteration: if node.round.previous.is_some() {
                        node.round.completed
                    } else {
                        node.round.iteration()
                    },
                    previous: node.round.previous.clone(),
                    bindings: self.bindings(i),
                }
            } else {
                Action::Build {
                    source: self.nodes[node.bindings[0]].output.unwrap(),
                    expansion: task.id.clone(),
                    scope: self.scope(i),
                    child_scope: task.scoped.then_some(self.last_scope),
                }
            };
            actions.push((run, action));
            break;
        }
        Ok(())
    }

    pub fn take_ready(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.changed)
            .into_iter()
            .filter(|&index| matches!(self.nodes[index].kind, Kind::Leaf) && self.ready(index))
            .collect()
    }
}
