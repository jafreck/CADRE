//! Deterministic, session-wide scheduler. Native values stay on the host;
//! durable runs additionally commit portable copies before exposing results.
pub mod admission;
mod checkpoint;
pub mod execution;
pub mod schema;
pub mod session;
mod workflow;
pub mod workspace;
use checkpoint::Journal;
pub use checkpoint::{Attempt, Durable, Recovery, Snapshot, Values};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use workflow::{
    Acceptance, Expansion, MAX_ITERATIONS, MAX_RETRIES, MAX_TASKS, Output, Resume, Workflow,
};
pub use workflow::{
    CheckFailure, CommandSettlement, CompletionMode, Failure, Retry, RetryPolicy, RetryState, Task,
    Verification, VerificationLoop,
};

pub const PROCESS_LIMIT: usize = 4;
pub const DEFAULT_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_GRANTS: u32 = 64;
pub type Bindings = BTreeMap<String, u32>;

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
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
        #[serde(skip_serializing_if = "Option::is_none")]
        builder: Option<String>,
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
        completion: CompletionMode,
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
    Stop,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Running,
    Paused,
    Draining,
    Unwritable(&'static str),
}

// At most one uncommitted change per grant. Keep changes, not queued
// snapshots, so a sibling's save cannot expose a later mutation.
#[derive(Serialize)]
enum Change {
    Flush(u32, Values),
    Return {
        invocation: u32,
        task: usize,
        result: Returned,
    },
}

impl Change {
    fn is_completion(&self) -> bool {
        matches!(
            self,
            Self::Return {
                result: Returned::Success { .. },
                ..
            }
        )
    }
}

#[derive(Serialize)]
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
    pending: VecDeque<(Change, usize)>,
    pending_bytes: usize,
    building: Option<String>,
    registered: usize,
    dirty: bool,
    phase: Phase,
}

impl Run {
    fn new(workflow: Workflow, journal: Option<Journal>, deadlines: BTreeMap<usize, u64>) -> Self {
        let phase = if workflow.failure.is_some() {
            Phase::Draining
        } else {
            Phase::Running
        };
        Self {
            workflow,
            journal,
            deadlines,
            grants: BTreeMap::new(),
            launching: None,
            saving: None,
            pending: VecDeque::new(),
            pending_bytes: 0,
            building: None,
            registered: 0,
            dirty: false,
            phase,
        }
    }

    fn can_grant(&self) -> bool {
        self.phase == Phase::Running && self.building.is_none() && self.saving.is_none()
    }

    fn stopping(&self) -> bool {
        matches!(self.phase, Phase::Draining | Phase::Unwritable(_))
    }

    fn invoked(&self, invocation: u32) -> bool {
        self.grants.contains_key(&invocation) && self.launching != Some(invocation)
    }

    fn built(
        &mut self,
        shape: Expansion,
        failed: bool,
        lanes: &BTreeMap<String, u32>,
    ) -> Result<(), &'static str> {
        if self.building.as_ref() != Some(&shape.id) {
            return Err("unexpected expansion");
        }
        let task = self.building.take().unwrap();
        if self.stopping() {
            return Ok(());
        }
        let registering = self.registered < self.workflow.expansion_count();
        // A new builder decision belongs to this run. Rejecting a changed
        // registration must not overwrite a valid checkpoint.
        self.dirty |= !registering;
        let result = if failed {
            Err("expansion builder failed")
        } else if registering {
            self.workflow
                .matches_expansion(self.registered, &shape)
                .then_some(())
                .ok_or("expansion changed since checkpoint")
        } else {
            self.workflow.install(shape, lanes)
        };
        match result {
            Ok(()) => self.registered += 1,
            Err(message) => {
                self.workflow.failure = Some(Failure {
                    task,
                    message: message.into(),
                    invocation: None,
                });
            }
        }
        Ok(())
    }

    fn apply_pending(&mut self) -> Barrier {
        // Share a revision only between adjacent completions. A flush needs
        // its own acknowledgement and a spent retry its own settlement.
        loop {
            let (change, bytes) = self.pending.pop_front().unwrap();
            self.pending_bytes -= bytes;
            match change {
                Change::Flush(invocation, changes) => {
                    self.journal.as_mut().unwrap().metadata.extend(changes);
                    return Barrier::Flush(invocation);
                }
                Change::Return {
                    invocation,
                    task,
                    result,
                } => {
                    let completion = matches!(result, Returned::Success { .. });
                    self.accept(invocation, task, result);
                    if self.workflow.failure.is_some() {
                        return Barrier::Stop;
                    }
                    if !completion
                        || !self
                            .pending
                            .front()
                            .is_some_and(|(next, _)| next.is_completion())
                    {
                        return Barrier::Progress;
                    }
                }
            }
        }
    }

    fn valid_output(&self, index: usize, output: Option<&Completion>) -> bool {
        let durable = self.journal.is_some();
        let mode = self.workflow.mode(index, durable);
        (durable || mode == CompletionMode::Portable) == output.is_some()
            && output.is_none_or(|out| {
                (durable || out.changes.is_empty())
                    && (mode != CompletionMode::Metadata || out.value.is_null())
            })
    }

    fn accept(&mut self, invocation: u32, index: usize, result: Returned) {
        let acceptance = match self.phase {
            Phase::Unwritable(_) => return,
            Phase::Draining => {
                let Returned::Success {
                    output: Some(completion),
                    verification,
                } = &result
                else {
                    return;
                };
                if self.journal.is_none()
                    || !completion.changes.values().all(schema::portable)
                    || verification
                        .as_ref()
                        .is_some_and(|v| v.error_code.is_some())
                {
                    return;
                }
                Acceptance::Receipt
            }
            _ if self.journal.is_some() => Acceptance::Durable,
            _ => Acceptance::Ephemeral,
        };
        let task = self.workflow.definition.tasks[index].id.clone();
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
                    Ok(None)
                } else {
                    Err(code)
                }
            }
            Returned::Success {
                output,
                verification,
            } => {
                let (value, changes) = output.map(|out| (out.value, out.changes)).unzip();
                self.workflow
                    .complete(
                        &task,
                        Output {
                            reference: Some(invocation),
                            value,
                        },
                        verification,
                        acceptance,
                    )
                    .map(|()| changes)
                    .map_err(str::to_owned)
            }
        };
        let changes = match result {
            Ok(changes) => changes,
            Err(_) if acceptance == Acceptance::Receipt => return,
            Err(message) => {
                self.workflow.failure = Some(Failure {
                    task: task.clone(),
                    message,
                    invocation: Some(invocation),
                });
                None
            }
        };
        if let Some(journal) = &mut self.journal {
            journal.attempts.retain(|a| a.task != task);
            if let Some(changes) = changes {
                journal.metadata.extend(changes);
            }
            self.dirty = true;
        }
    }

    fn drain(&mut self, run: u32, actions: &mut Vec<(u32, Action)>) -> Option<usize> {
        self.pending_bytes = 0;
        for (change, _) in std::mem::take(&mut self.pending) {
            match change {
                Change::Flush(invocation, _) => {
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
                Change::Return {
                    invocation,
                    task,
                    result,
                } => self.accept(invocation, task, result),
            }
        }
        let revoked = self.launching.take().map(|invocation| {
            let index = self.grants.remove(&invocation).unwrap();
            let task = &self.workflow.definition.tasks[index];
            self.journal
                .as_mut()
                .unwrap()
                .attempts
                .retain(|a| a.task != task.id);
            self.dirty = true;
            index
        });
        for &invocation in self.grants.keys() {
            actions.push((run, Action::Cancel { invocation }));
        }
        revoked
    }

    fn checkpoint(&mut self, barrier: Barrier) -> Result<Action, &'static str> {
        let journal = self.journal.as_mut().unwrap();
        let expected_revision = journal.revision;
        journal.revision = expected_revision
            .checked_add(1)
            .ok_or("revision exhausted")?;
        if barrier == Barrier::Launch {
            // Exactly one intent per launch revision: writer:revision is
            // the attempt identity, even when sibling receipts are batched.
            let definition = &self.workflow.definition;
            let index = self.grants[&self.launching.unwrap()];
            let id = &definition.tasks[index].id;
            journal.attempts.push(Attempt::new(
                &journal.workflow_id,
                &journal.run_key,
                id,
                definition.step(id, &self.workflow.rounds),
                &journal.writer,
                journal.revision,
            ));
        }
        let terminal = barrier == Barrier::Stop
            || (self.workflow.completed()
                && self
                    .workflow
                    .outputs
                    .values()
                    .all(|o| o.reference.is_some()));
        let snapshot = journal.snapshot(&mut self.workflow, terminal);
        snapshot.check_size(journal.budget)?;
        self.saving = Some(barrier);
        self.dirty = false;
        Ok(Action::SaveCheckpoint {
            expected_revision,
            snapshot: Box::new(snapshot),
        })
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
            completion: workflow.mode(self.grants[&invocation], self.journal.is_some()),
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
        let tails = workflow
            .definition
            .tasks
            .iter()
            .enumerate()
            .map(|(index, task)| (task.id.clone(), workflow.tail(index)))
            .collect();
        Ok((order, tails))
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
                let run = self.last_run + 1;
                let mut state = Run::new(workflow, journal, deadlines);
                if matches!(resume, Resume::Commit) {
                    actions.push((run, state.checkpoint(Barrier::Progress)?));
                }
                self.last_run = run;
                self.runs.insert(run, state);
                if matches!(resume, Resume::Continue) {
                    self.progress(run, &mut actions);
                }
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
                tasks,
                error,
            } => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                state.built(
                    Expansion {
                        id: expansion,
                        tasks,
                    },
                    error.is_some(),
                    &self.lanes,
                )?;
                if !state.stopping() && state.workflow.failure.is_some() {
                    self.stop(run, Phase::Draining, &mut actions);
                }
                self.progress(run, &mut actions);
                run
            }
            Input::Cancel(run) => {
                if run == 0 || run > self.last_run {
                    return Err("unknown run");
                }
                if self.runs.get(&run).is_some_and(|s| !s.stopping()) {
                    self.stop(run, Phase::Draining, &mut actions);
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
                    if barrier == Barrier::Stop {
                        self.stopped(run, &mut actions);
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
                self.queue(run, Change::Flush(invocation, changes), &mut actions);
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
        let valid = match &result {
            Returned::Success { output, .. } => state.valid_output(task, output.as_ref()),
            _ => true,
        };
        if !valid && !state.stopping() {
            return Err("INVALID_OUTPUT_MODE");
        }
        state.grants.remove(&invocation);
        *self
            .lanes
            .get_mut(&state.workflow.definition.tasks[task].lane)
            .unwrap() += 1;
        if state.stopping() {
            if valid {
                state.accept(invocation, task, result);
            }
            self.progress(run, actions);
        } else {
            self.queue(
                run,
                Change::Return {
                    invocation,
                    task,
                    result,
                },
                actions,
            );
        }
        Ok(())
    }

    fn stop(&mut self, run: u32, phase: Phase, actions: &mut Vec<(u32, Action)>) {
        let state = self.runs.get_mut(&run).unwrap();
        let stopping = state.stopping();
        state.phase = phase;
        if !stopping && let Some(task) = state.drain(run, actions) {
            *self
                .lanes
                .get_mut(&state.workflow.definition.tasks[task].lane)
                .unwrap() += 1;
        }
    }

    fn queue(&mut self, run: u32, change: Change, actions: &mut Vec<(u32, Action)>) {
        // Only changes blocked by a writer are retained. Bound their combined
        // encoded size across runs; on overflow leave committed intents intact.
        let bytes = if self.runs[&run].saving.is_some() {
            let budget = self.snapshot_bytes.unwrap_or(DEFAULT_SNAPSHOT_BYTES);
            let used: usize = self.runs.values().map(|s| s.pending_bytes).sum();
            let Ok(bytes) = checkpoint::encoded_size(&change, budget - used) else {
                // Drain synchronously, rejecting all waiting flushes in order.
                // The outstanding save still gets its own acknowledgement.
                self.runs
                    .get_mut(&run)
                    .unwrap()
                    .pending
                    .push_back((change, 0));
                self.stop(run, Phase::Unwritable("PENDING_RESULTS_TOO_LARGE"), actions);
                return;
            };
            bytes
        } else {
            0
        };
        let state = self.runs.get_mut(&run).unwrap();
        state.pending_bytes += bytes;
        state.pending.push_back((change, bytes));
        self.progress(run, actions);
    }

    /// A cancelled callback still owns its grant until it responds.
    pub fn check_active(&self, run: u32, invocation: u32) -> Result<(), &'static str> {
        if !self.runs.get(&run).is_some_and(|s| {
            s.invoked(invocation)
                && s.saving != Some(Barrier::Flush(invocation))
                && !s
                    .pending
                    .iter()
                    .any(|(c, _)| matches!(c, Change::Flush(i, _) if *i == invocation))
        }) {
            return Err("unknown, uncommitted or settled invocation");
        }
        Ok(())
    }

    fn save(&mut self, run: u32, barrier: Barrier, actions: &mut Vec<(u32, Action)>) {
        match self.runs.get_mut(&run).unwrap().checkpoint(barrier) {
            Ok(action) => actions.push((run, action)),
            Err(message) => self.save_failed(run, barrier, message, actions),
        }
    }

    fn save_failed(
        &mut self,
        run: u32,
        barrier: Barrier,
        message: &'static str,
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
        self.stop(run, Phase::Unwritable(message), actions);
        self.progress(run, actions);
    }

    fn stopped(&mut self, run: u32, actions: &mut Vec<(u32, Action)>) {
        let workflow = &mut self.runs.get_mut(&run).unwrap().workflow;
        let outcome = match workflow.failure.take() {
            Some(failure) => Outcome::Failed {
                invocation: failure.invocation,
                builder: workflow.is_expansion(&failure.task).then_some(failure.task),
                message: failure.message,
            },
            None => Outcome::Cancelled,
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
                .any(|(c, _)| matches!(c, Change::Return { .. }))
        {
            let invocation = state.launching.take().unwrap();
            actions.push((run, state.invoke(invocation)));
        }
        if !state.pending.is_empty() {
            let barrier = state.apply_pending();
            if barrier == Barrier::Stop {
                self.stop(run, Phase::Draining, actions);
            } else if state.journal.is_some() {
                self.save(run, barrier, actions);
                return;
            }
        }
        let state = self.runs.get_mut(&run).unwrap();
        if state.stopping() && !state.grants.is_empty() {
            return;
        }
        if let Phase::Unwritable(message) = state.phase {
            actions.push(self.finish(
                run,
                Outcome::PersistenceError {
                    message: message.into(),
                },
            ));
            return;
        }
        if state.stopping() && state.dirty && state.journal.is_some() {
            self.save(run, Barrier::Stop, actions);
            return;
        }
        let rebuilding = state.registered < state.workflow.expansion_count();
        if state.stopping()
            && state.workflow.failure.is_none()
            && (!state.workflow.completed() || rebuilding)
        {
            actions.push(self.finish(run, Outcome::Cancelled));
            return;
        }
        let workflow = &mut state.workflow;
        if state.grants.is_empty()
            && let Some(journal) = &mut state.journal
            && let Some(index) = workflow.uncertain(&journal.attempts)
        {
            let outcome = Outcome::Uncertain {
                attempt: journal.attempts.remove(index),
                revision: journal.revision,
                metadata: std::mem::take(&mut journal.metadata),
            };
            actions.push(self.finish(run, outcome));
            return;
        }
        if workflow.failure.is_some() {
            self.stopped(run, actions);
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
        if state.building.is_some() || (state.phase == Phase::Paused && rebuilding) {
            return;
        }
        if state.phase == Phase::Running {
            state.building = workflow.advance_controls(
                state.registered,
                &mut self.last_invocation,
                run,
                actions,
            );
            if state.building.is_some() {
                return;
            }
            if state.dirty && state.journal.is_some() {
                self.save(run, Barrier::Progress, actions);
                return;
            }
        }
        if workflow.completed() {
            let outputs = std::mem::take(&mut workflow.outputs)
                .into_iter()
                .map(|(id, output)| (id, output.reference.unwrap()))
                .collect();
            actions.push(self.finish(run, Outcome::Completed { outputs }));
        } else if state.phase == Phase::Running {
            workflow.enqueue(run, &mut self.ready);
        }
    }

    fn finish(&mut self, run: u32, outcome: Outcome) -> (u32, Action) {
        self.runs.remove(&run);
        self.ready.retain(|(id, _)| *id != run);
        (run, Action::Finish { outcome })
    }

    fn grant(&mut self, actions: &mut Vec<(u32, Action)>) -> bool {
        self.lanes.entry("default".into()).or_insert(1);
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
                    && self.lanes[&state.workflow.definition.tasks[*index].lane] > 0
            })
            .max_by_key(|(_, (id, task))| {
                let workflow = &self.runs[id].workflow;
                let definition = &workflow.definition;
                (
                    definition.priority,
                    workflow.tail(*task),
                    definition.tasks[*task].weight,
                )
            })
        else {
            return false;
        };
        let (run, task) = self.ready.remove(index);
        self.last_invocation += 1;
        let invocation = self.last_invocation;
        let state = self.runs.get_mut(&run).unwrap();
        *self
            .lanes
            .get_mut(&state.workflow.definition.tasks[task].lane)
            .unwrap() -= 1;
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
