//! Deterministic, session-wide scheduler. Native values stay on the host;
//! durable runs additionally commit portable copies before exposing results.
pub mod admission;
mod checkpoint;
pub mod execution;
pub mod schema;
mod workflow;
pub mod workspace;
use checkpoint::Journal;
pub use checkpoint::{Attempt, Durable, Recovery, Snapshot, State, Values};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
pub use workflow::{
    CheckFailure, CommandSettlement, Retry, RetryPolicy, RetryState, Task, Verification,
    VerificationLoop,
};
use workflow::{
    Expansion, Failure, MAX_ITERATIONS, MAX_RETRIES, MAX_TASKS, Output, Resume, Workflow,
};

pub const PROCESS_LIMIT: usize = 4;
pub const DEFAULT_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_GRANTS: u32 = 64;
pub type Bindings = BTreeMap<String, u32>;

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    #[serde(deserialize_with = "schema::read_value")]
    pub value: Value,
    pub changes: Values,
}

#[derive(Clone, Debug)]
pub enum Input {
    /// Reconsider timed work without a run-specific input (`Transition.run` is zero).
    Tick,
    Start {
        priority: i32,
        tasks: Vec<Task>,
        loops: Vec<VerificationLoop>,
        durable: Option<Box<Durable>>,
    },
    Respond {
        run: u32,
        invocation: u32,
        error: Option<String>,
        output: Option<Completion>,
        verification: Option<Verification>,
    },
    /// A settled scoped agent failure, never an arbitrary host callback error.
    AgentFailed {
        run: u32,
        invocation: u32,
        code: String,
        retry_after_ms: Option<u32>,
    },
    Flush {
        run: u32,
        invocation: u32,
        changes: Values,
    },
    Saved {
        run: u32,
        revision: u32,
        committed: Option<u32>,
    },
    Built {
        run: u32,
        expansion: String,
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
        message: String,
    },
    PersistenceError {
        message: String,
    },
    Uncertain {
        attempt: Attempt,
        revision: u32,
        metadata: Values,
    },
    Cancelled,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub struct Context {
    pub attempt: Attempt,
    pub revision: u32,
    pub metadata: Values,
}

fn initial_iteration() -> u8 {
    1
}

fn first_iteration(iteration: &u8) -> bool {
    *iteration == initial_iteration()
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
    },
    Assemble {
        reference: u32,
        entries: Bindings,
    },
    Invoke {
        callback: String,
        invocation: u32,
        bindings: Bindings,
        #[serde(default = "initial_iteration", skip_serializing_if = "first_iteration")]
        iteration: u8,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        failures: Vec<CheckFailure>,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry: Option<Retry>,
        #[serde(skip_serializing_if = "Option::is_none")]
        durable: Option<Context>,
    },
    Restore {
        values: BTreeMap<u32, Value>,
    },
    SaveCheckpoint {
        expected_revision: u32,
        snapshot: Box<Snapshot>,
    },
    Flushed {
        invocation: u32,
        revision: u32,
        committed: bool,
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

#[derive(Clone, Copy, PartialEq)]
enum Barrier {
    Launch,
    Progress,
    Flush(u32),
    Failure,
}

// At most one uncommitted change per grant. Keep changes, not queued
// snapshots, so a sibling's save cannot expose a later mutation.
enum Change {
    Flush(u32, Values),
    Return {
        invocation: u32,
        task: usize,
        result: Returned,
    },
}

enum Returned {
    Success {
        output: Option<Completion>,
        verification: Option<Verification>,
    },
    Error(String),
    AgentFailed {
        code: String,
        retry_after_ms: Option<u32>,
        at: u64,
    },
}

struct Run {
    workflow: Workflow,
    journal: Option<Journal>,
    deadlines: BTreeMap<usize, u64>,
    grants: BTreeMap<u32, usize>,
    launching: Option<u32>,
    saving: Option<Barrier>,
    pending: VecDeque<Change>,
    building: Option<String>,
    registered: usize,
    graph_dirty: bool,
    paused: bool,
    cancelled: bool,
    persistence_error: Option<String>,
}

impl Run {
    fn can_grant(&self) -> bool {
        !self.stopping() && !self.paused && self.building.is_none() && self.saving.is_none()
    }

    fn stopping(&self) -> bool {
        self.cancelled || self.persistence_error.is_some() || self.workflow.failure.is_some()
    }

    fn invoked(&self, invocation: u32) -> bool {
        self.grants.contains_key(&invocation) && self.launching != Some(invocation)
    }

    fn apply(&mut self, change: Change) -> Barrier {
        match change {
            Change::Flush(invocation, changes) => {
                self.journal.as_mut().unwrap().metadata.extend(changes);
                Barrier::Flush(invocation)
            }
            Change::Return {
                invocation,
                task,
                result,
            } => self.respond(invocation, task, result),
        }
    }

    fn respond(&mut self, invocation: u32, index: usize, result: Returned) -> Barrier {
        let task = self.workflow.definition.tasks[index].id.clone();
        if let Some(journal) = &mut self.journal {
            journal.attempts.retain(|a| a.task != task);
        }
        let result = match result {
            Returned::Error(message) => Err(message),
            Returned::AgentFailed {
                code,
                retry_after_ms,
                at,
            } => {
                if let Some(delay) = self.workflow.retry(index, &code, retry_after_ms) {
                    self.deadlines
                        .insert(index, at.saturating_add(delay.into()));
                    return Barrier::Progress;
                }
                Err(code)
            }
            Returned::Success {
                output,
                verification,
            } => {
                let value = output.map(|completion| {
                    if let Some(journal) = &mut self.journal {
                        journal.metadata.extend(completion.changes);
                    }
                    completion.value
                });
                self.workflow
                    .complete(
                        &task,
                        Output {
                            reference: Some(invocation),
                            value,
                        },
                        verification,
                        self.journal.is_some(),
                    )
                    .map_err(str::to_owned)
            }
        };
        if let Err(message) = result {
            self.workflow.failure = Some(Failure {
                task,
                message,
                invocation: Some(invocation),
            });
            return Barrier::Failure;
        }
        Barrier::Progress
    }

    fn stop(&mut self, run: u32, actions: &mut Vec<(u32, Action)>) {
        for change in self.pending.drain(..) {
            if let Change::Flush(invocation, _) = change {
                let revision = self.journal.as_ref().unwrap().revision;
                actions.push((
                    run,
                    Action::Flushed {
                        invocation,
                        revision,
                        committed: false,
                    },
                ));
            }
        }
        if let Some(invocation) = self.launching.take() {
            self.grants.remove(&invocation);
        }
        for &invocation in self.grants.keys() {
            actions.push((run, Action::Cancel { invocation }));
        }
    }

    fn invoke(&self, invocation: u32) -> Action {
        let workflow = &self.workflow;
        let task = &workflow.definition.tasks[self.grants[&invocation]];
        let step = workflow.definition.step(&task.id, &workflow.rounds);
        let bindings = task
            .dependencies
            .iter()
            .map(|id| (id.clone(), workflow.outputs[id].reference.unwrap()))
            .collect();
        let durable = self.journal.as_ref().map(|journal| Context {
            attempt: journal.attempts.last().unwrap().clone(),
            revision: journal.revision,
            metadata: journal.metadata.clone(),
        });
        Action::Invoke {
            callback: step.callback.to_owned(),
            invocation,
            bindings,
            iteration: step.iteration.unwrap_or_else(initial_iteration),
            failures: step.failures(),
            retry: workflow.retries.get(&task.id).map(|r| r.feedback.clone()),
            durable,
        }
    }
}

#[derive(Default)]
pub struct Scheduler {
    pub admission: admission::Admission,
    snapshot_bytes: Option<usize>,
    now: u64,
    last_run: u32,
    last_invocation: u32,
    runs: BTreeMap<u32, Run>,
    ready: Vec<(u32, usize)>,
    lanes: BTreeMap<String, u32>,
}

impl Scheduler {
    /// Configure the session once, before starting any runs.
    pub fn set_lanes(&mut self, mut lanes: BTreeMap<String, u32>) -> Result<(), &'static str> {
        if self.last_run != 0 || !self.lanes.is_empty() {
            return Err("scheduler lanes already initialized");
        }
        lanes.entry("default".into()).or_insert(1);
        let mut remaining = MAX_GRANTS;
        for (name, &capacity) in &lanes {
            if !workflow::valid_id(name) || capacity == 0 || capacity > remaining {
                return Err("expected named lanes with positive capacities totaling at most 64");
            }
            remaining -= capacity;
        }
        self.lanes = lanes;
        Ok(())
    }

    pub fn plan(
        &self,
        tasks: Vec<Task>,
    ) -> Result<(Vec<String>, BTreeMap<String, u32>), &'static str> {
        let (workflow, order) = Workflow::analyze(0, tasks, vec![], &self.lanes)?;
        Ok((order, workflow.tails))
    }

    pub fn with_snapshot_budget(bytes: usize) -> Self {
        Self {
            snapshot_bytes: Some(bytes),
            ..Self::default()
        }
    }

    pub fn is_active(&self, invocation: u32) -> bool {
        self.runs
            .values()
            .any(|s| s.invoked(invocation) && !s.stopping())
    }

    /// Next graph backoff in monotonic milliseconds. An expired task waiting
    /// for a lane or a commit needs no timer: settlement will reconsider it.
    pub fn wake_at(&self) -> Option<u64> {
        self.runs
            .values()
            .filter(|state| state.can_grant())
            .flat_map(|state| state.deadlines.values().copied())
            .min()
    }

    /// Session teardown retires all grants; no further launches are possible.
    pub fn shutdown(self) -> Vec<(u32, Action)> {
        let mut actions = Vec::new();
        for (&run, state) in &self.runs {
            if !state.stopping() {
                for &invocation in state.grants.keys().filter(|&&i| state.invoked(i)) {
                    actions.push((run, Action::Cancel { invocation }));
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
                durable,
            } => {
                let max_invocations = MAX_TASKS as u32
                    * (2 * u32::from(MAX_ITERATIONS)).max(1 + 2 * u32::from(MAX_RETRIES));
                if self.runs.len() >= 64 || self.last_run >= u32::MAX / max_invocations {
                    return Err("scheduler run limit reached");
                }
                let (mut workflow, _) = Workflow::analyze(priority, tasks, loops, &self.lanes)?;
                let (journal, resume) = match durable {
                    Some(options) => {
                        let (journal, resume) = Journal::open(
                            *options,
                            &mut workflow,
                            self.snapshot_bytes.unwrap_or(DEFAULT_SNAPSHOT_BYTES),
                            &self.lanes,
                        )?;
                        (Some(journal), resume)
                    }
                    None => (None, Resume::Continue),
                };
                // Restart the full delay for each unfinished retry. Persist
                // the duration (including provider hint), never a clock value.
                let mut deadlines = BTreeMap::new();
                if !workflow.retries.is_empty() {
                    for (index, task) in workflow.definition.tasks.iter().enumerate() {
                        if let Some(retry) = workflow.retries.get(&task.id)
                            && !workflow.outputs.contains_key(&task.id)
                        {
                            deadlines.insert(index, now.saturating_add(retry.delay_ms.into()));
                        }
                    }
                }
                self.last_run += 1;
                let run = self.last_run;
                self.runs.insert(
                    run,
                    Run {
                        workflow,
                        journal,
                        deadlines,
                        grants: BTreeMap::new(),
                        launching: None,
                        saving: None,
                        pending: VecDeque::new(),
                        building: None,
                        registered: 0,
                        graph_dirty: false,
                        paused: false,
                        cancelled: false,
                        persistence_error: None,
                    },
                );
                match resume {
                    Resume::Commit => self.save(run, Barrier::Progress, &mut actions),
                    Resume::Continue => self.progress(run, &mut actions),
                }
                run
            }
            Input::Pause(run) | Input::Resume(run) => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                state.paused = matches!(input, Input::Pause(_));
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
                tasks,
                error,
            } => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                if state.building.as_ref() != Some(&expansion) {
                    return Err("unexpected expansion");
                }
                state.building = None;
                if !state.stopping() {
                    let shape = Expansion {
                        id: expansion.clone(),
                        tasks,
                    };
                    let result = if error.is_some() {
                        Err("expansion builder failed")
                    } else if let Some(saved) = state.workflow.expansions.get(state.registered) {
                        if saved == &shape {
                            Ok(())
                        } else {
                            Err("expansion changed since checkpoint")
                        }
                    } else {
                        state.graph_dirty = true;
                        state.workflow.install(shape, &self.lanes)
                    };
                    match result {
                        Ok(()) => state.registered += 1,
                        Err(message) => {
                            state.workflow.failure = Some(Failure {
                                task: expansion,
                                message: message.into(),
                                invocation: None,
                            });
                            state.stop(run, &mut actions);
                        }
                    }
                }
                self.progress(run, &mut actions);
                run
            }
            Input::Cancel(run) => {
                if run == 0 || run > self.last_run {
                    return Err("unknown run");
                }
                if let Some(state) = self.runs.get_mut(&run)
                    && !state.stopping()
                {
                    state.cancelled = true;
                    state.stop(run, &mut actions);
                    self.progress(run, &mut actions);
                }
                run
            }
            Input::Saved {
                run,
                revision,
                committed,
            } => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                if state.journal.as_ref().map(|s| s.revision) != Some(revision) {
                    return Err("stale checkpoint acknowledgement");
                }
                let barrier = state.saving.take().ok_or("no outstanding save")?;
                if committed != Some(revision) {
                    self.save_failed(run, barrier, "checkpoint not committed", &mut actions);
                } else {
                    if let Barrier::Flush(invocation) = barrier {
                        actions.push((
                            run,
                            Action::Flushed {
                                invocation,
                                revision,
                                committed: true,
                            },
                        ));
                    }
                    if barrier == Barrier::Failure {
                        self.failed(run, &mut actions);
                    } else {
                        self.progress(run, &mut actions);
                    }
                }
                run
            }
            Input::Flush {
                run,
                invocation,
                changes,
            } => {
                self.check_active(run, invocation)?;
                let state = self.runs.get_mut(&run).unwrap();
                if state.stopping() {
                    return Err("invocation stopping");
                }
                if state.journal.is_none() {
                    return Err("flush requires a durable run");
                }
                state.pending.push_back(Change::Flush(invocation, changes));
                self.progress(run, &mut actions);
                run
            }
            Input::Respond {
                run,
                invocation,
                error,
                output,
                verification,
            } => {
                let result = match error {
                    Some(error) => Returned::Error(error),
                    None => Returned::Success {
                        output,
                        verification,
                    },
                };
                self.settle(run, invocation, result, &mut actions)?;
                run
            }
            Input::AgentFailed {
                run,
                invocation,
                code,
                retry_after_ms,
            } => {
                let result = Returned::AgentFailed {
                    code,
                    retry_after_ms,
                    at: now,
                };
                self.settle(run, invocation, result, &mut actions)?;
                run
            }
        };
        for state in self.runs.values_mut() {
            state.deadlines.retain(|_, at| *at > now);
        }
        while !self.ready.is_empty() && self.grant(&mut actions) {}
        Ok(Transition { run, actions })
    }

    fn settle(
        &mut self,
        run: u32,
        invocation: u32,
        result: Returned,
        actions: &mut Vec<(u32, Action)>,
    ) -> Result<(), &'static str> {
        self.check_active(run, invocation)?;
        let state = self.runs.get_mut(&run).unwrap();
        let task = state.grants[&invocation];
        if let Returned::Success { output, .. } = &result
            && !state.stopping()
        {
            let workflow = &state.workflow;
            let durable = state.journal.is_some();
            let needs_output =
                durable || workflow.expects_portable_output(&workflow.definition.tasks[task]);
            if needs_output != output.is_some()
                || (!durable && output.as_ref().is_some_and(|out| !out.changes.is_empty()))
            {
                return Err("INVALID_OUTPUT_MODE");
            }
        }
        state.grants.remove(&invocation);
        if !state.stopping() {
            state.pending.push_back(Change::Return {
                invocation,
                task,
                result,
            });
        }
        self.progress(run, actions);
        Ok(())
    }

    /// A cancelled callback still owns its grant until it responds.
    pub fn check_active(&self, run: u32, invocation: u32) -> Result<(), &'static str> {
        if !self.runs.get(&run).is_some_and(|s| {
            s.invoked(invocation)
                && s.saving != Some(Barrier::Flush(invocation))
                && !s
                    .pending
                    .iter()
                    .any(|c| matches!(c, Change::Flush(i, _) if *i == invocation))
        }) {
            return Err("unknown, uncommitted or settled invocation");
        }
        Ok(())
    }

    fn save(&mut self, run: u32, barrier: Barrier, actions: &mut Vec<(u32, Action)>) {
        let state = self.runs.get_mut(&run).unwrap();
        let journal = state.journal.as_mut().unwrap();
        let expected_revision = journal.revision;
        let Some(next) = expected_revision.checked_add(1) else {
            self.save_failed(run, barrier, "revision exhausted", actions);
            return;
        };
        journal.revision = next;
        if barrier == Barrier::Launch {
            let definition = &state.workflow.definition;
            let index = state.grants[&state.launching.unwrap()];
            let id = &definition.tasks[index].id;
            journal.attempts.push(Attempt::new(
                &journal.workflow_id,
                &journal.run_key,
                id,
                definition.step(id, &state.workflow.rounds),
                &journal.writer,
                next,
            ));
        }
        let snapshot = journal.snapshot(&state.workflow);
        if let Err(message) = snapshot.check_size(journal.budget) {
            self.save_failed(run, barrier, message, actions);
            return;
        }
        state.saving = Some(barrier);
        actions.push((
            run,
            Action::SaveCheckpoint {
                expected_revision,
                snapshot: Box::new(snapshot),
            },
        ));
    }

    fn save_failed(
        &mut self,
        run: u32,
        barrier: Barrier,
        message: &str,
        actions: &mut Vec<(u32, Action)>,
    ) {
        let state = self.runs.get_mut(&run).unwrap();
        if let Barrier::Flush(invocation) = barrier {
            let revision = state.journal.as_ref().unwrap().revision;
            actions.push((
                run,
                Action::Flushed {
                    invocation,
                    revision,
                    committed: false,
                },
            ));
        }
        let stopping = state.stopping();
        state.persistence_error = Some(message.into());
        if !stopping {
            state.stop(run, actions);
        }
        self.progress(run, actions);
    }

    fn failed(&mut self, run: u32, actions: &mut Vec<(u32, Action)>) {
        let failure = self
            .runs
            .get_mut(&run)
            .unwrap()
            .workflow
            .failure
            .take()
            .unwrap();
        let outcome = Outcome::Failed {
            invocation: failure.invocation,
            message: failure.message,
        };
        actions.push(self.finish(run, outcome));
    }

    fn progress(&mut self, run: u32, actions: &mut Vec<(u32, Action)>) {
        let state = self.runs.get_mut(&run).unwrap();
        if state.saving.is_some() {
            return;
        }
        // Process already returned siblings before invoking a reserved grant:
        // a failed sibling must be able to stop that launch.
        if state.launching.is_some()
            && !state
                .pending
                .iter()
                .any(|c| matches!(c, Change::Return { .. }))
        {
            let invocation = state.launching.take().unwrap();
            actions.push((run, state.invoke(invocation)));
        }
        if let Some(change) = state.pending.pop_front() {
            let barrier = state.apply(change);
            if barrier == Barrier::Failure {
                state.stop(run, actions);
            } else if state.journal.is_some() {
                self.save(run, barrier, actions);
                return;
            }
        }
        if state.stopping() && !state.grants.is_empty() {
            return;
        }
        if let Some(message) = state.persistence_error.take() {
            actions.push(self.finish(run, Outcome::PersistenceError { message }));
            return;
        }
        if let Some(failure) = &state.workflow.failure {
            if let Some(journal) = &mut state.journal
                && failure.invocation.is_some()
            {
                journal.attempts.clear();
                self.save(run, Barrier::Failure, actions);
            } else {
                self.failed(run, actions);
            }
            return;
        }
        let rebuilding = state.registered < state.workflow.expansions.len();
        if state.cancelled && (!state.workflow.completed() || rebuilding) {
            actions.push(self.finish(run, Outcome::Cancelled));
            return;
        }
        let workflow = &mut state.workflow;
        if state.grants.is_empty()
            && let Some(journal) = &state.journal
            && let Some(index) = workflow.uncertain(&journal.attempts)
        {
            let outcome = Outcome::Uncertain {
                attempt: journal.attempts[index].clone(),
                revision: journal.revision,
                metadata: journal.metadata.clone(),
            };
            actions.push(self.finish(run, outcome));
            return;
        }
        let mut values = BTreeMap::new();
        for output in workflow.outputs.values_mut() {
            if output.reference.is_none() {
                self.last_invocation += 1;
                output.reference = Some(self.last_invocation);
                values.insert(self.last_invocation, output.value.clone().unwrap());
            }
        }
        if !values.is_empty() {
            actions.push((run, Action::Restore { values }));
        }
        if state.building.is_some() || (state.paused && rebuilding) {
            return;
        }
        if !state.paused {
            // Rebuild callback registrations in recorded order before any
            // resumed child can run. Builders receive an existing value ref.
            if let Some(id) = workflow
                .expansions
                .get(state.registered)
                .map(|e| &e.id)
                .or_else(|| {
                    workflow
                        .definition
                        .tasks
                        .iter()
                        .find(|t| t.expand && t.ready(&workflow.outputs))
                        .map(|t| &t.id)
                })
            {
                let parent = workflow
                    .definition
                    .tasks
                    .iter()
                    .find(|t| &t.id == id)
                    .unwrap();
                state.building = Some(id.clone());
                actions.push((
                    run,
                    Action::Build {
                        expansion: id.clone(),
                        source: workflow.outputs[&parent.dependencies[0]].reference.unwrap(),
                    },
                ));
                return;
            }
            // Nested joins may make their parents ready in the same turn.
            while let Some(join) = workflow.expansions.iter().find(|join| {
                !workflow.outputs.contains_key(&join.id)
                    && join
                        .tasks
                        .iter()
                        .all(|t| workflow.outputs.contains_key(&t.id))
            }) {
                let entries = join
                    .tasks
                    .iter()
                    .map(|t| (t.id.clone(), workflow.outputs[&t.id].reference.unwrap()))
                    .collect();
                self.last_invocation += 1;
                let reference = self.last_invocation;
                actions.push((run, Action::Assemble { reference, entries }));
                let value = state.journal.as_ref().map(|_| {
                    Value::Object(
                        join.tasks
                            .iter()
                            .map(|t| (t.id.clone(), workflow.outputs[&t.id].value.clone().unwrap()))
                            .collect(),
                    )
                });
                workflow.outputs.insert(
                    join.id.clone(),
                    Output {
                        reference: Some(reference),
                        value,
                    },
                );
                state.graph_dirty = true;
            }
            if std::mem::take(&mut state.graph_dirty) {
                if state.journal.is_some() {
                    self.save(run, Barrier::Progress, actions);
                } else {
                    self.progress(run, actions);
                }
                return;
            }
        }
        if workflow.completed() {
            let outputs = std::mem::take(&mut workflow.outputs)
                .into_iter()
                .map(|(id, output)| (id, output.reference.unwrap()))
                .collect();
            actions.push(self.finish(run, Outcome::Completed { outputs }));
        } else if !state.paused {
            self.enqueue(run);
        }
    }

    fn finish(&mut self, run: u32, outcome: Outcome) -> (u32, Action) {
        self.runs.remove(&run);
        self.ready.retain(|(id, _)| *id != run);
        (run, Action::Finish { outcome })
    }

    fn enqueue(&mut self, run: u32) {
        let state = &self.runs[&run];
        let workflow = &state.workflow;
        let mut queued = [false; MAX_TASKS];
        for &task in state.grants.values() {
            queued[task] = true;
        }
        for &(owner, task) in &self.ready {
            if owner == run {
                queued[task] = true;
            }
        }
        for (index, task) in workflow.definition.tasks.iter().enumerate() {
            if !queued[index]
                && !task.expand
                && !workflow.outputs.contains_key(&task.id)
                && task.ready(&workflow.outputs)
            {
                self.ready.push((run, index));
            }
        }
    }

    fn grant(&mut self, actions: &mut Vec<(u32, Action)>) -> bool {
        let mut available = self.lanes.clone();
        available.entry("default".into()).or_insert(1);
        for state in self.runs.values() {
            for &index in state.grants.values() {
                let lane = &state.workflow.definition.tasks[index].lane;
                *available.get_mut(lane).unwrap() -= 1;
            }
        }
        // max_by_key takes the last tie, so traverse newest first.
        let Some((index, _)) = self
            .ready
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, (id, index))| {
                let state = &self.runs[id];
                state.can_grant()
                    && !state.deadlines.contains_key(index)
                    && available[&state.workflow.definition.tasks[*index].lane] > 0
            })
            .max_by_key(|(_, (id, task))| {
                let workflow = &self.runs[id].workflow;
                let definition = &workflow.definition;
                let task = &definition.tasks[*task];
                (definition.priority, workflow.tails[&task.id], task.weight)
            })
        else {
            return false;
        };
        let (run, task) = self.ready.remove(index);
        self.last_invocation += 1;
        let invocation = self.last_invocation;
        let state = self.runs.get_mut(&run).unwrap();
        state.grants.insert(invocation, task);
        if state.journal.is_some() {
            state.launching = Some(invocation);
            self.save(run, Barrier::Launch, actions);
        } else {
            actions.push((run, state.invoke(invocation)));
        }
        true
    }
}
