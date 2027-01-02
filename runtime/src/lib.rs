//! In-memory scheduling. Applications own results, persistence and restart decisions.
pub mod admission;
pub mod execution;
pub mod schema;
pub mod session;
#[cfg(windows)]
mod windows;
mod workflow;
pub mod workspace;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use workflow::Workflow;
pub use workflow::{
    CheckFailure, CommandSettlement, CompletionMode, Control, Decision, MAX_CHECKS, MAX_ITERATIONS,
    MAX_RETRIES, MAX_TASKS, Reason, Retry, RetryPolicy, Task, Verification, VerificationLoop,
};

/// Default per-session process slots, including services.
pub const PROCESS_LIMIT: usize = 16;

/// Session budgets. Graph size includes dynamic children across all rounds.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    pub max_tasks: u32,
    pub max_depth: u32,
    pub max_callbacks: u32,
    pub max_processes: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_tasks: MAX_TASKS as u32,
            max_depth: 128,
            max_callbacks: 256,
            max_processes: PROCESS_LIMIT as u32,
        }
    }
}

impl Limits {
    /// Bound accepted requests separately from work allowed to run concurrently.
    pub fn admission_window(&self) -> usize {
        self.max_processes as usize + self.max_callbacks as usize + 64
    }

    fn max_pending(&self) -> usize {
        // Leave space for stops, acknowledgements, and lease cleanup under pressure.
        self.admission_window() * 2 + self.max_callbacks as usize * 2 + 512
    }
}

pub type Bindings = BTreeMap<String, u32>;

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub struct RecoveryCallback {
    pub scope: u32,
    pub task: String,
    pub failure: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    #[serde(deserialize_with = "schema::read_value")]
    pub value: Value,
}

#[derive(Clone, Debug)]
pub enum Input {
    /// Reconsider timed work without a run-specific input (`Transition.run` is zero).
    Tick,
    Start {
        priority: i32,
        tasks: Vec<Task>,
        loops: Vec<VerificationLoop>,
        await_completion: bool,
        observe_attempts: bool,
    },
    Respond {
        run: u32,
        invocation: u32,
        error: Option<String>,
        output: Option<Completion>,
        verification: Option<Verification>,
    },
    ApprovalFailed {
        run: u32,
        invocation: u32,
        message: String,
    },
    /// A settled scoped agent failure, never an arbitrary host callback error.
    AgentFailed {
        run: u32,
        invocation: u32,
        code: String,
        retry_after_ms: Option<u32>,
    },
    Acknowledged {
        run: u32,
        invocation: u32,
        success: bool,
    },
    Built {
        run: u32,
        expansion: String,
        decision: Option<Decision>,
        tasks: Vec<Task>,
        error: Option<String>,
    },
    Pause(u32),
    Resume(u32),
    Cancel(u32),
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum Outcome {
    Completed {
        outputs: Bindings,
    },
    Failed {
        invocation: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        builder: Option<String>,
        message: String,
    },
    Cancelled,
}

fn initial_iteration() -> u32 {
    1
}

fn first_iteration(iteration: &u32) -> bool {
    *iteration == initial_iteration()
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AttemptStatus {
    Success,
    Failed,
    Cancelled,
    Retrying,
    Repairing,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Action {
    Build {
        expansion: String,
        source: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        child_scope: Option<u32>,
    },
    Assemble {
        expansion: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<u32>,
        reference: u32,
        entries: Bindings,
    },
    Decide {
        task: String,
        scope: u32,
        child_scope: u32,
        iteration: u32,
        bindings: Bindings,
        #[serde(skip_serializing_if = "Option::is_none")]
        previous: Option<Bindings>,
    },
    Resolved {
        task: String,
        scope: u32,
        reference: u32,
        entries: Bindings,
        reason: Reason,
    },
    Invoke {
        task: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_expansion: Option<String>,
        callback: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        recovery: Option<RecoveryCallback>,
        invocation: u32,
        completion: CompletionMode,
        bindings: Bindings,
        #[serde(default = "initial_iteration", skip_serializing_if = "first_iteration")]
        iteration: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        failures: Vec<CheckFailure>,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry: Option<Retry>,
    },
    /// The callback and its scoped jobs succeeded. Await the host before publishing.
    AttemptCompleted {
        invocation: u32,
    },
    AttemptSettled {
        invocation: u32,
        status: AttemptStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Cancel {
        invocation: u32,
    },
    Finish {
        outcome: Outcome,
    },
}

#[derive(Debug)]
pub struct Transition {
    pub run: u32,
    pub actions: Vec<(u32, Action)>,
}

enum Phase {
    Running,
    Paused,
    Draining(Outcome),
}

struct Grant {
    task: usize,
    lane: String,
    awaiting_ack: bool,
    retired: bool,
}

struct Run {
    workflow: Workflow,
    phase: Phase,
    deadlines: BTreeMap<usize, u64>,
    grants: BTreeMap<u32, Grant>,
    retired_grants: usize,
    await_completion: bool,
    observe_attempts: bool,
}

impl Run {
    fn can_grant(&self) -> bool {
        matches!(self.phase, Phase::Running)
            && self.workflow.pending_build().is_none()
            && self.retired_grants == 0
    }

    fn stopping(&self) -> bool {
        matches!(self.phase, Phase::Draining(_))
    }

    fn invoked(&self, invocation: u32) -> bool {
        self.grants
            .get(&invocation)
            .is_some_and(|g| !g.awaiting_ack)
    }

    fn active(&self, invocation: u32) -> bool {
        !self.stopping()
            && self
                .grants
                .get(&invocation)
                .is_some_and(|grant| !grant.awaiting_ack && !grant.retired)
    }

    fn stop(&mut self, run: u32, outcome: Outcome, actions: &mut Vec<(u32, Action)>) {
        if !self.stopping() {
            // Let already started completion hooks settle. No new work can use their results.
            for &invocation in self.grants.keys().filter(|&&i| self.active(i)) {
                actions.push((run, Action::Cancel { invocation }));
            }
            self.phase = Phase::Draining(outcome);
        }
    }

    fn invoke(&self, invocation: u32) -> Action {
        let workflow = &self.workflow;
        let index = self.grants[&invocation].task;
        let task = &workflow.definition.tasks[index];
        let step = workflow.step(index);
        Action::Invoke {
            scope: workflow.scope(index),
            task: task.id.clone(),
            parent_expansion: workflow.parent_expansion(index).map(str::to_owned),
            callback: step.callback.to_owned(),
            recovery: workflow.recovery(index),
            invocation,
            completion: workflow.mode(index),
            bindings: workflow.bindings(index),
            iteration: step.iteration,
            failures: step.failures.to_vec(),
            retry: workflow.feedback(index),
        }
    }
}

// Sort within each lane once, rather than rescanning a whole expansion on every grant.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Ready {
    rank: Reverse<(i32, u32, u32)>,
    sequence: u64,
    run: u32,
    task: usize,
}

#[derive(Default)]
pub struct Scheduler {
    pub admission: admission::Admission,
    limits: Limits,
    active_callbacks: u32,
    now: u64,
    last_run: u32,
    last_invocation: u32,
    runs: BTreeMap<u32, Run>,
    sequence: u64,
    ready: BTreeMap<String, BTreeSet<Ready>>,
    lanes: BTreeMap<String, u32>,
}

impl Scheduler {
    pub fn with_limits(limits: Limits) -> Result<Self, &'static str> {
        if [
            limits.max_tasks,
            limits.max_depth,
            limits.max_callbacks,
            limits.max_processes,
        ]
        .contains(&0)
        {
            return Err("session limits must be positive");
        }
        if limits.max_callbacks > 1_000_000 || limits.max_processes > 1_000_000 {
            return Err("callback and process capacity cannot exceed 1000000");
        }
        Ok(Self {
            limits,
            admission: admission::Admission::new(limits.max_processes as usize),
            ..Self::default()
        })
    }

    /// Configure the session once, before starting any runs.
    pub fn set_lanes(&mut self, mut lanes: BTreeMap<String, u32>) -> Result<(), &'static str> {
        if self.last_run != 0 || !self.lanes.is_empty() {
            return Err("scheduler lanes already initialized");
        }
        lanes.entry("default".into()).or_insert(1);
        for (name, &capacity) in &lanes {
            if !workflow::valid_id(name) || capacity == 0 || capacity > self.limits.max_callbacks {
                return Err("expected named lanes with positive capacities within maxCallbacks");
            }
        }
        self.lanes = lanes;
        Ok(())
    }

    pub fn plan(
        &self,
        tasks: Vec<Task>,
        loops: Vec<VerificationLoop>,
    ) -> Result<(Vec<String>, BTreeMap<String, u32>), &'static str> {
        let workflow = Workflow::analyze(0, tasks, loops, &self.lanes, self.limits)?;
        let tails = workflow
            .definition
            .tasks
            .iter()
            .enumerate()
            .map(|(index, task)| (task.id.clone(), workflow.tail(index)))
            .collect();
        Ok((workflow.order(), tails))
    }

    pub fn is_active(&self, invocation: u32) -> bool {
        self.runs.values().any(|s| s.active(invocation))
    }

    fn active_in(&self, run: u32, invocation: u32) -> bool {
        self.runs.get(&run).is_some_and(|s| s.active(invocation))
    }

    /// Next graph backoff in monotonic milliseconds. An expired task waiting
    /// for a lane needs no timer: settlement will reconsider it.
    pub fn wake_at(&self) -> Option<u64> {
        self.runs
            .values()
            .filter(|state| !state.deadlines.is_empty() && state.can_grant())
            .flat_map(|state| state.deadlines.values().copied())
            .filter(|&at| at > self.now)
            .min()
    }

    /// Session teardown retires all grants; no further launches are possible.
    pub fn shutdown(self) -> Vec<(u32, Action)> {
        let mut actions = Vec::new();
        for (&run, state) in &self.runs {
            if !state.stopping() {
                for &invocation in state.grants.keys().filter(|&&i| {
                    state.invoked(i) && !state.workflow.retired(state.grants[&i].task)
                }) {
                    actions.push((run, Action::Cancel { invocation }));
                }
            }
            if state.observe_attempts {
                for &invocation in state.grants.keys() {
                    actions.push((
                        run,
                        Action::AttemptSettled {
                            invocation,
                            status: AttemptStatus::Cancelled,
                            message: None,
                        },
                    ));
                }
            }
        }
        for run in self.runs.into_keys() {
            actions.push((
                run,
                Action::Finish {
                    outcome: Outcome::Cancelled,
                },
            ));
        }
        actions
    }

    pub fn advance(&mut self, now: u64, input: Input) -> Result<Transition, &'static str> {
        if now < self.now {
            return Err("time moved backwards");
        }
        self.now = now;
        let mut actions = Vec::new();
        let run = match input {
            Input::Tick => 0,
            Input::Start {
                priority,
                tasks,
                loops,
                await_completion,
                observe_attempts,
            } => {
                if self.last_run == u32::MAX {
                    return Err("scheduler run limit reached");
                }
                let workflow = Workflow::analyze(priority, tasks, loops, &self.lanes, self.limits)?;
                self.last_run += 1;
                let run = self.last_run;
                self.runs.insert(
                    run,
                    Run {
                        workflow,
                        phase: Phase::Running,
                        deadlines: BTreeMap::new(),
                        grants: BTreeMap::new(),
                        retired_grants: 0,
                        await_completion,
                        observe_attempts,
                    },
                );
                self.progress(run, &mut actions);
                run
            }
            Input::Pause(run) | Input::Resume(run) => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                if !state.stopping() {
                    state.phase = if matches!(input, Input::Pause(_)) {
                        Phase::Paused
                    } else {
                        Phase::Running
                    };
                }
                self.progress(run, &mut actions);
                run
            }
            // A builder can cross a terminal cancellation or sibling failure.
            Input::Built { run, .. }
                if run != 0 && run <= self.last_run && !self.runs.contains_key(&run) =>
            {
                run
            }
            Input::Built {
                run,
                expansion,
                decision,
                tasks,
                error,
            } => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                if state.workflow.pending_build().map(|(id, _)| id) != Some(&expansion) {
                    return Err("unexpected expansion");
                }
                if !state.stopping() {
                    let result =
                        state
                            .workflow
                            .install(decision, tasks, error.is_some(), &self.lanes);
                    if let Err(message) = result {
                        state.stop(
                            run,
                            Outcome::Failed {
                                builder: Some(expansion),
                                invocation: None,
                                message: message.into(),
                            },
                            &mut actions,
                        );
                    }
                }
                self.progress(run, &mut actions);
                run
            }
            Input::Cancel(run) => {
                if run == 0 || run > self.last_run {
                    return Err("unknown run");
                }
                if let Some(state) = self.runs.get_mut(&run) {
                    state.stop(run, Outcome::Cancelled, &mut actions);
                    self.progress(run, &mut actions);
                }
                run
            }
            Input::ApprovalFailed {
                run,
                invocation,
                message,
            } => {
                self.check_active(run, invocation)?;
                self.settle(
                    run,
                    invocation,
                    AttemptStatus::Failed,
                    Some(message),
                    false,
                    &mut actions,
                );
                run
            }
            Input::Respond {
                run,
                invocation,
                error,
                output,
                verification,
            } => {
                self.check_active(run, invocation)?;
                let state = self.runs.get_mut(&run).unwrap();
                let index = state.grants[&invocation].task;
                let mut failure = error;
                let mut status = AttemptStatus::Success;
                if failure.is_none() && !state.stopping() && !state.workflow.retired(index) {
                    let mode = state.workflow.mode(index);
                    if (mode == CompletionMode::Portable) != output.is_some() {
                        return Err("INVALID_OUTPUT_MODE");
                    }
                    match state
                        .workflow
                        .validate(index, output.as_ref(), verification)
                    {
                        Err(message) => failure = Some(message.into()),
                        Ok(false) => status = AttemptStatus::Repairing,
                        Ok(true) if state.await_completion => {
                            state.grants.get_mut(&invocation).unwrap().awaiting_ack = true;
                            actions.push((run, Action::AttemptCompleted { invocation }));
                        }
                        Ok(true) => state.workflow.publish(index, invocation),
                    }
                }
                if state.invoked(invocation) {
                    self.settle(run, invocation, status, failure, true, &mut actions);
                }
                run
            }
            Input::Acknowledged {
                run,
                invocation,
                success,
            } => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                let grant = state
                    .grants
                    .get(&invocation)
                    .filter(|g| g.awaiting_ack)
                    .ok_or("no pending completion for invocation")?;
                if success && !state.stopping() && !state.workflow.retired(grant.task) {
                    state.workflow.publish(grant.task, invocation);
                }
                self.settle(
                    run,
                    invocation,
                    AttemptStatus::Success,
                    (!success).then(|| "Completion hook failed".into()),
                    false,
                    &mut actions,
                );
                run
            }
            Input::AgentFailed {
                run,
                invocation,
                code,
                retry_after_ms,
            } => {
                self.check_active(run, invocation)?;
                let state = self.runs.get_mut(&run).unwrap();
                let index = state.grants[&invocation].task;
                let status = if !state.stopping()
                    && !state.workflow.retired(index)
                    && let Some(delay) = state.workflow.retry(index, &code, retry_after_ms)
                {
                    state
                        .deadlines
                        .insert(index, now.saturating_add(delay.into()));
                    AttemptStatus::Retrying
                } else {
                    AttemptStatus::Failed
                };
                self.settle(run, invocation, status, Some(code), true, &mut actions);
                run
            }
        };
        while !self.ready.is_empty() && self.grant(&mut actions) {}
        Ok(Transition { run, actions })
    }

    pub fn check_active(&self, run: u32, invocation: u32) -> Result<(), &'static str> {
        self.runs
            .get(&run)
            .filter(|s| s.invoked(invocation))
            .map(|_| ())
            .ok_or("unknown or settled invocation")
    }

    fn pending_scope(&self, run: u32) -> Option<u32> {
        self.runs
            .get(&run)?
            .workflow
            .pending_build()
            .map(|(_, scope)| scope)
    }

    fn settle(
        &mut self,
        run: u32,
        invocation: u32,
        status: AttemptStatus,
        error: Option<String>,
        recoverable: bool,
        actions: &mut Vec<(u32, Action)>,
    ) {
        let state = self.runs.get_mut(&run).unwrap();
        let grant = state.grants.remove(&invocation).unwrap();
        self.active_callbacks -= 1;
        let index = grant.task;
        if grant.retired {
            state.retired_grants -= 1;
        }
        *self.lanes.get_mut(&grant.lane).unwrap() += 1;
        // A failed ledger acknowledgement must still stop a recovering loop,
        // even when another child has already failed and retired this scope.
        let status =
            if state.stopping() || (grant.retired && !(grant.awaiting_ack && error.is_some())) {
                AttemptStatus::Cancelled
            } else if error.is_some() && status != AttemptStatus::Retrying {
                AttemptStatus::Failed
            } else {
                status
            };
        if state.observe_attempts {
            actions.push((
                run,
                Action::AttemptSettled {
                    invocation,
                    message: error.clone(),
                    status,
                },
            ));
        }
        if status == AttemptStatus::Failed
            && let Some(message) = error
        {
            if recoverable && state.workflow.recover(index, invocation) {
                for queue in self.ready.values_mut() {
                    queue.retain(|item| item.run != run || !state.workflow.retired(item.task));
                }
                state.deadlines.retain(|&i, _| !state.workflow.retired(i));
                for (&invocation, grant) in &mut state.grants {
                    if grant.retired || !state.workflow.retired(grant.task) {
                        continue;
                    }
                    grant.retired = true;
                    state.retired_grants += 1;
                    if !grant.awaiting_ack {
                        actions.push((run, Action::Cancel { invocation }));
                    }
                }
            } else {
                state.stop(
                    run,
                    Outcome::Failed {
                        invocation: Some(invocation),
                        builder: None,
                        message,
                    },
                    actions,
                );
            }
        }
        self.progress(run, actions);
    }

    fn progress(&mut self, run: u32, actions: &mut Vec<(u32, Action)>) {
        let state = self.runs.get_mut(&run).unwrap();
        if state.can_grant() {
            if let Err(message) = state.workflow.advance_controls(
                &mut self.last_invocation,
                run,
                actions,
                &self.lanes,
            ) {
                state.stop(
                    run,
                    Outcome::Failed {
                        invocation: None,
                        builder: None,
                        message: message.into(),
                    },
                    actions,
                );
            } else if state.workflow.pending_build().is_none() {
                for task in state.workflow.take_ready() {
                    let workflow = &state.workflow;
                    let definition = &workflow.definition;
                    self.sequence += 1;
                    self.ready
                        .entry(workflow.lane(task).to_owned())
                        .or_default()
                        .insert(Ready {
                            rank: Reverse((
                                definition.priority,
                                workflow.tail(task),
                                definition.tasks[task].weight,
                            )),
                            sequence: self.sequence,
                            run,
                            task,
                        });
                }
            }
        }
        if state.stopping() {
            if !state.grants.is_empty() {
                return;
            }
        } else if !state.workflow.completed() {
            return;
        }
        let state = self.runs.remove(&run).unwrap();
        if state.stopping() {
            for queue in self.ready.values_mut() {
                queue.retain(|item| item.run != run);
            }
        }
        let outcome = match state.phase {
            Phase::Draining(outcome) => outcome,
            _ => Outcome::Completed {
                outputs: state.workflow.outputs(),
            },
        };
        actions.push((run, Action::Finish { outcome }));
    }

    fn grant(&mut self, actions: &mut Vec<(u32, Action)>) -> bool {
        if self.active_callbacks >= self.limits.max_callbacks {
            return false;
        }
        self.lanes.entry("default".into()).or_insert(1);
        let Some(item) = self
            .ready
            .iter()
            .filter(|(lane, _)| self.lanes[*lane] > 0)
            .filter_map(|(_, queue)| {
                queue.iter().find(|item| {
                    let state = &self.runs[&item.run];
                    state.can_grant()
                        && state
                            .deadlines
                            .get(&item.task)
                            .is_none_or(|&at| at <= self.now)
                })
            })
            .min()
            .copied()
        else {
            return false;
        };
        let Ready { run, task, .. } = item;
        let state = self.runs.get_mut(&run).unwrap();
        state.deadlines.remove(&task);
        let lane = state.workflow.lane(task).to_owned();
        self.ready.get_mut(&lane).unwrap().remove(&item);
        let Some(invocation) = self.last_invocation.checked_add(1) else {
            state.stop(
                run,
                Outcome::Failed {
                    invocation: None,
                    builder: None,
                    message: "session invocation IDs exhausted".into(),
                },
                actions,
            );
            self.progress(run, actions);
            return true;
        };
        self.last_invocation = invocation;
        self.active_callbacks += 1;
        *self.lanes.get_mut(&lane).unwrap() -= 1;
        state.grants.insert(
            invocation,
            Grant {
                task,
                lane,
                awaiting_ack: false,
                retired: false,
            },
        );
        actions.push((run, state.invoke(invocation)));
        true
    }
}
