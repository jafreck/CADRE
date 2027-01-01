//! Deterministic, single-slot scheduler. Native values stay on the host;
//! durable runs additionally commit portable copies before exposing results.
mod checkpoint;
pub mod execution;
pub mod workspace;
use checkpoint::Resume;
pub use checkpoint::{
    Attempt, CheckFailure, Durable, Recovery, Snapshot, State, Values, Verification,
    VerificationLoop,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub type Bindings = BTreeMap<String, u32>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    pub dependencies: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub value: Value,
    pub changes: Values,
}

#[derive(Clone, Debug)]
pub enum Input {
    Start {
        priority: i32,
        tasks: Vec<Task>,
        durable: Option<Box<Durable>>,
    },
    Respond {
        run: u32,
        invocation: u32,
        error: Option<String>,
        output: Option<Completion>,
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
    pub iteration: u8,
    pub failures: Vec<CheckFailure>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Action {
    Invoke {
        callback: String,
        invocation: u32,
        bindings: Bindings,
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
    Flush,
    Progress,
}

struct Run {
    priority: i32,
    pending: Vec<Task>,
    tails: BTreeMap<String, usize>,
    outputs: Bindings,
    snapshot: Option<Box<Snapshot>>,
    saving: Option<Barrier>,
    cancelled: bool,
    persistence_error: Option<String>,
}

impl Run {
    fn new(priority: i32, tasks: Vec<Task>) -> Result<Self, &'static str> {
        if !(1..=64).contains(&tasks.len()) {
            return Err("expected 1 to 64 tasks");
        }
        let mut ids = BTreeSet::new();
        for task in &tasks {
            if !(1..=64).contains(&task.id.len()) || !ids.insert(&task.id) {
                return Err("task IDs must be unique and 1 to 64 bytes");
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

        // Reverse topological order gives the longest remaining unit-cost path.
        let mut tails = BTreeMap::new();
        while tails.len() < tasks.len() {
            let before = tails.len();
            for task in &tasks {
                if tails.contains_key(&task.id) {
                    continue;
                }
                let children = tasks.iter().filter(|t| t.dependencies.contains(&task.id));
                let tail = children
                    .map(|t| tails.get(&t.id).copied())
                    .try_fold(0, |n, length| Some(n.max(length?)));
                if let Some(length) = tail {
                    tails.insert(task.id.clone(), length + 1);
                }
            }
            if tails.len() == before {
                return Err("dependency cycle");
            }
        }
        Ok(Self {
            priority,
            pending: tasks,
            tails,
            outputs: Bindings::new(),
            snapshot: None,
            saving: None,
            cancelled: false,
            persistence_error: None,
        })
    }
}

struct Grant {
    run: u32,
    invocation: u32,
    task: Task,
}

#[derive(Default)]
pub struct Scheduler {
    now: u64,
    last_run: u32,
    last_invocation: u32,
    runs: BTreeMap<u32, Run>,
    ready: Vec<(u32, Task)>,
    active: Option<Grant>,
}

impl Scheduler {
    pub fn is_active(&self, invocation: u32) -> bool {
        self.active.as_ref().is_some_and(|grant| {
            let state = &self.runs[&grant.run];
            grant.invocation == invocation
                && !state.cancelled
                && state.saving != Some(Barrier::Launch)
        })
    }

    /// Session teardown retires the entire lane; no further grants are possible.
    pub fn shutdown(self) -> Vec<(u32, Action)> {
        let mut actions = Vec::new();
        if let Some(grant) = self.active.filter(|g| {
            let state = &self.runs[&g.run];
            !state.cancelled && state.saving != Some(Barrier::Launch)
        }) {
            actions.push((
                grant.run,
                Action::Cancel {
                    invocation: grant.invocation,
                },
            ));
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
            Input::Start {
                priority,
                tasks,
                durable,
            } => {
                if self.runs.len() >= 64 || self.last_run >= u32::MAX / (64 * 16) {
                    return Err("scheduler run limit reached");
                }
                let mut state = Run::new(priority, tasks)?;
                let mut resume = Resume::Continue;
                if let Some(options) = durable {
                    let (snapshot, action) = Snapshot::open(*options, &state.pending, priority)?;
                    state.snapshot = Some(Box::new(snapshot));
                    resume = action;
                }
                self.last_run += 1;
                let run = self.last_run;
                self.runs.insert(run, state);
                match resume {
                    Resume::Uncertain(attempt) => {
                        let snapshot = self.runs[&run].snapshot.as_ref().unwrap();
                        let outcome = Outcome::Uncertain {
                            attempt,
                            revision: snapshot.revision,
                            metadata: snapshot.metadata.clone(),
                        };
                        actions.push(self.finish(run, outcome));
                    }
                    Resume::Commit => self.save(run, Barrier::Progress, &mut actions),
                    Resume::Continue => self.progress(run, &mut actions),
                }
                run
            }
            Input::Cancel(run) => {
                if run == 0 || run > self.last_run {
                    return Err("unknown run");
                }
                if let Some(state) = self.runs.get_mut(&run)
                    && !state.cancelled
                {
                    state.cancelled = true;
                    if let Some(grant) = self.active.as_ref().filter(|g| g.run == run) {
                        if state.saving != Some(Barrier::Launch) {
                            actions.push((
                                run,
                                Action::Cancel {
                                    invocation: grant.invocation,
                                },
                            ));
                        }
                    } else if state.saving.is_none() {
                        actions.push(self.finish(run, Outcome::Cancelled));
                    }
                }
                run
            }
            Input::Saved {
                run,
                revision,
                committed,
            } => {
                let state = self.runs.get_mut(&run).ok_or("unknown run")?;
                if state.snapshot.as_ref().map(|s| s.revision) != Some(revision) {
                    return Err("stale checkpoint acknowledgement");
                }
                let barrier = state.saving.take().ok_or("no outstanding save")?;
                if committed != Some(revision) {
                    self.save_failed(run, barrier, "checkpoint not committed", &mut actions);
                } else {
                    match barrier {
                        Barrier::Launch if state.cancelled => {
                            self.active = None;
                            actions.push(self.finish(run, Outcome::Cancelled));
                        }
                        Barrier::Launch => actions.push(self.invoke()),
                        Barrier::Flush => actions.push((
                            run,
                            Action::Flushed {
                                invocation: self.active.as_ref().unwrap().invocation,
                                revision,
                                committed: true,
                            },
                        )),
                        Barrier::Progress => self.progress(run, &mut actions),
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
                if state.persistence_error.is_some() || state.cancelled {
                    return Err("invocation stopping");
                }
                let snapshot = state
                    .snapshot
                    .as_mut()
                    .ok_or("flush requires a durable run")?;
                snapshot.metadata.extend(changes);
                self.save(run, Barrier::Flush, &mut actions);
                run
            }
            Input::Respond {
                run,
                invocation,
                error,
                output,
            } => {
                self.check_active(run, invocation)?;
                let state = self.runs.get_mut(&run).unwrap();
                if error.is_none()
                    && !state.cancelled
                    && state.snapshot.is_some() != output.is_some()
                {
                    return Err("wrong callback output mode");
                }
                let granted = self.active.take().unwrap().task;
                let task = granted.id.clone();
                if let Some(message) = state.persistence_error.take() {
                    actions.push(self.finish(run, Outcome::PersistenceError { message }));
                } else if state.cancelled {
                    actions.push(self.finish(run, Outcome::Cancelled));
                } else if let Some(snapshot) = state.snapshot.as_mut() {
                    if let Some(message) = error {
                        snapshot.state = State::Failed { task, message };
                    } else {
                        let Completion { value, changes } = output.unwrap();
                        snapshot.metadata.extend(changes);
                        snapshot.complete(task.clone(), value);
                        if snapshot.outputs.contains_key(&task) {
                            state.outputs.insert(task, invocation);
                        } else if snapshot.state == State::Ready {
                            state.pending.push(granted);
                        }
                    }
                    self.save(run, Barrier::Progress, &mut actions);
                } else if let Some(message) = error {
                    actions.push(self.finish(
                        run,
                        Outcome::Failed {
                            invocation: Some(invocation),
                            message,
                        },
                    ));
                } else {
                    state.outputs.insert(task, invocation);
                    self.progress(run, &mut actions);
                }
                run
            }
        };
        while self.active.is_none() && !self.ready.is_empty() {
            if !self.grant(&mut actions) {
                break;
            }
        }
        Ok(Transition { run, actions })
    }

    fn check_active(&self, run: u32, invocation: u32) -> Result<(), &'static str> {
        if !self
            .active
            .as_ref()
            .is_some_and(|g| (g.run, g.invocation) == (run, invocation))
            || self.runs[&run].saving.is_some()
        {
            return Err("unknown, uncommitted or settled invocation");
        }
        Ok(())
    }

    fn save(&mut self, run: u32, barrier: Barrier, actions: &mut Vec<(u32, Action)>) {
        let state = self.runs.get_mut(&run).unwrap();
        let snapshot = state.snapshot.as_mut().unwrap();
        let expected_revision = snapshot.revision;
        let Some(next) = expected_revision.checked_add(1) else {
            self.save_failed(run, barrier, "revision exhausted", actions);
            return;
        };
        snapshot.revision = next;
        if barrier == Barrier::Launch {
            snapshot.launch(&self.active.as_ref().unwrap().task.id, next);
        }
        if let Err(message) = snapshot.check_size() {
            self.save_failed(run, barrier, message, actions);
            return;
        }
        state.saving = Some(barrier);
        actions.push((
            run,
            Action::SaveCheckpoint {
                expected_revision,
                snapshot: snapshot.clone(),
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
        if barrier == Barrier::Flush {
            let state = self.runs.get_mut(&run).unwrap();
            state.persistence_error = Some(message.into());
            let invocation = self.active.as_ref().unwrap().invocation;
            actions.push((
                run,
                Action::Flushed {
                    invocation,
                    revision: state.snapshot.as_ref().unwrap().revision,
                    committed: false,
                },
            ));
            if !state.cancelled {
                state.cancelled = true;
                actions.push((run, Action::Cancel { invocation }));
            }
        } else {
            if barrier == Barrier::Launch {
                self.active = None;
            }
            actions.push(self.finish(
                run,
                Outcome::PersistenceError {
                    message: message.into(),
                },
            ));
        }
    }

    fn progress(&mut self, run: u32, actions: &mut Vec<(u32, Action)>) {
        let state = self.runs.get_mut(&run).unwrap();
        if let Some(snapshot) = &state.snapshot {
            if let State::Failed { message, .. } = &snapshot.state {
                let outcome = Outcome::Failed {
                    invocation: None,
                    message: message.clone(),
                };
                actions.push(self.finish(run, outcome));
                return;
            }
            // Rehydrate committed values under fresh session-local references.
            if state.outputs.is_empty() && !snapshot.outputs.is_empty() {
                let mut values = BTreeMap::new();
                for (id, value) in &snapshot.outputs {
                    self.last_invocation += 1;
                    state.outputs.insert(id.clone(), self.last_invocation);
                    values.insert(self.last_invocation, value.clone());
                }
                state.pending.retain(|t| !state.outputs.contains_key(&t.id));
                actions.push((run, Action::Restore { values }));
            }
        }
        if state.outputs.len() == state.tails.len() {
            let outputs = std::mem::take(&mut state.outputs);
            actions.push(self.finish(run, Outcome::Completed { outputs }));
        } else if state.cancelled {
            actions.push(self.finish(run, Outcome::Cancelled));
        } else {
            self.enqueue(run);
        }
    }

    fn finish(&mut self, run: u32, outcome: Outcome) -> (u32, Action) {
        self.runs.remove(&run);
        self.ready.retain(|(id, _)| *id != run);
        (run, Action::Finish { outcome })
    }

    fn enqueue(&mut self, run: u32) {
        let state = self.runs.get_mut(&run).unwrap();
        let ready = state.pending.extract_if(.., |t| {
            t.dependencies.iter().all(|d| state.outputs.contains_key(d))
        });
        self.ready.extend(ready.map(|t| (run, t)));
    }

    fn grant(&mut self, actions: &mut Vec<(u32, Action)>) -> bool {
        // max_by_key takes the last tie, so traverse newest first.
        let Some((index, _)) = self
            .ready
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, (id, _))| self.runs[id].saving.is_none())
            .max_by_key(|(_, (id, task))| {
                let state = &self.runs[id];
                (state.priority, state.tails[&task.id])
            })
        else {
            return false;
        };
        let (run, task) = self.ready.remove(index);
        self.last_invocation += 1;
        self.active = Some(Grant {
            run,
            invocation: self.last_invocation,
            task,
        });
        if self.runs[&run].snapshot.is_some() {
            self.save(run, Barrier::Launch, actions);
        } else {
            actions.push(self.invoke());
        }
        true
    }

    fn invoke(&self) -> (u32, Action) {
        let grant = self.active.as_ref().unwrap();
        let run = grant.run;
        let task = &grant.task;
        let outputs = &self.runs[&run].outputs;
        let bindings = task
            .dependencies
            .iter()
            .map(|id| (id.clone(), outputs[id]))
            .collect();
        let mut callback = task.id.clone();
        let durable = self.runs[&run].snapshot.as_ref().map(|s| {
            let State::Running { attempt } = &s.state else {
                unreachable!()
            };
            let (name, iteration, failures) = s.step(&task.id);
            callback = name.to_owned();
            Context {
                attempt: attempt.clone(),
                revision: s.revision,
                metadata: s.metadata.clone(),
                iteration,
                failures,
            }
        });
        (
            run,
            Action::Invoke {
                callback,
                invocation: grant.invocation,
                bindings,
                durable,
            },
        )
    }
}
