//! Deterministic, single-slot scheduler. Native values stay on the host;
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
use std::collections::BTreeMap;
pub use workflow::{CheckFailure, Task, Verification, VerificationLoop};
use workflow::{Failure, MAX_ITERATIONS, MAX_TASKS, Output, Resume, Workflow};

pub const PROCESS_LIMIT: usize = 4;
pub const DEFAULT_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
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
    Invoke {
        callback: String,
        invocation: u32,
        bindings: Bindings,
        #[serde(default = "initial_iteration", skip_serializing_if = "first_iteration")]
        iteration: u8,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        failures: Vec<CheckFailure>,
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
    workflow: Workflow,
    journal: Option<Journal>,
    saving: Option<Barrier>,
    cancelled: bool,
    persistence_error: Option<String>,
}

struct Grant {
    run: u32,
    invocation: u32,
    task: usize,
    attempt: Option<Attempt>,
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
    active: Option<Grant>,
}

impl Scheduler {
    pub fn with_snapshot_budget(bytes: usize) -> Self {
        Self {
            snapshot_bytes: Some(bytes),
            ..Self::default()
        }
    }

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
                loops,
                durable,
            } => {
                let max_invocations = MAX_TASKS as u32 * 2 * u32::from(MAX_ITERATIONS);
                if self.runs.len() >= 64 || self.last_run >= u32::MAX / max_invocations {
                    return Err("scheduler run limit reached");
                }
                let mut workflow = Workflow::new(priority, tasks, loops)?;
                let (journal, resume) = match durable {
                    Some(options) => {
                        let (journal, resume) = Journal::open(
                            *options,
                            &mut workflow,
                            self.snapshot_bytes.unwrap_or(DEFAULT_SNAPSHOT_BYTES),
                        )?;
                        (Some(journal), resume)
                    }
                    None => (None, Resume::Continue),
                };
                self.last_run += 1;
                let run = self.last_run;
                self.runs.insert(
                    run,
                    Run {
                        workflow,
                        journal,
                        saving: None,
                        cancelled: false,
                        persistence_error: None,
                    },
                );
                match resume {
                    Resume::Uncertain(attempt) => {
                        let journal = self.runs[&run].journal.as_ref().unwrap();
                        let outcome = Outcome::Uncertain {
                            attempt,
                            revision: journal.revision,
                            metadata: journal.metadata.clone(),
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
                if state.journal.as_ref().map(|s| s.revision) != Some(revision) {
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
                let journal = state
                    .journal
                    .as_mut()
                    .ok_or("flush requires a durable run")?;
                journal.metadata.extend(changes);
                self.save(run, Barrier::Flush, &mut actions);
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
                let granted = self.active.as_ref().unwrap().task;
                let workflow = &mut state.workflow;
                let task = &workflow.definition.tasks[granted];
                let durable = state.journal.is_some();
                if error.is_none() && !state.cancelled {
                    let needs_output = durable || workflow.expects_portable_output(task);
                    if needs_output != output.is_some()
                        || (!durable && output.as_ref().is_some_and(|out| !out.changes.is_empty()))
                    {
                        return Err("INVALID_OUTPUT_MODE");
                    }
                }
                self.active = None;
                if let Some(message) = state.persistence_error.take() {
                    actions.push(self.finish(run, Outcome::PersistenceError { message }));
                } else if state.cancelled {
                    actions.push(self.finish(run, Outcome::Cancelled));
                } else {
                    let task = task.id.clone();
                    let result = if let Some(message) = error {
                        Err(message)
                    } else {
                        let value = output.map(|completion| {
                            if let Some(journal) = &mut state.journal {
                                journal.metadata.extend(completion.changes);
                            }
                            completion.value
                        });
                        workflow
                            .complete(
                                &task,
                                Output {
                                    reference: Some(invocation),
                                    value,
                                },
                                verification,
                                durable,
                            )
                            .map_err(str::to_owned)
                    };
                    if let Err(message) = result {
                        workflow.failure = Some(Failure {
                            task,
                            message,
                            invocation: (!durable).then_some(invocation),
                        });
                    }
                    if durable {
                        self.save(run, Barrier::Progress, &mut actions);
                    } else {
                        self.progress(run, &mut actions);
                    }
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

    /// A cancelled callback still owns its grant until it responds.
    pub fn check_active(&self, run: u32, invocation: u32) -> Result<(), &'static str> {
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
        let journal = state.journal.as_mut().unwrap();
        let expected_revision = journal.revision;
        let Some(next) = expected_revision.checked_add(1) else {
            self.save_failed(run, barrier, "revision exhausted", actions);
            return;
        };
        journal.revision = next;
        if barrier == Barrier::Launch {
            let grant = self.active.as_mut().unwrap();
            let definition = &state.workflow.definition;
            let task = &definition.tasks[grant.task].id;
            grant.attempt = Some(Attempt::new(
                &journal.workflow_id,
                &journal.run_key,
                task,
                definition.step(task, &state.workflow.rounds),
                &journal.writer,
                next,
            ));
        }
        let attempt = self
            .active
            .as_ref()
            .filter(|g| g.run == run)
            .and_then(|g| g.attempt.as_ref());
        let snapshot = journal.snapshot(&state.workflow, attempt);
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
        if barrier == Barrier::Flush {
            let state = self.runs.get_mut(&run).unwrap();
            state.persistence_error = Some(message.into());
            let invocation = self.active.as_ref().unwrap().invocation;
            actions.push((
                run,
                Action::Flushed {
                    invocation,
                    revision: state.journal.as_ref().unwrap().revision,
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
        let workflow = &mut state.workflow;
        if let Some(failure) = workflow.failure.take() {
            let outcome = Outcome::Failed {
                invocation: failure.invocation,
                message: failure.message,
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
        if workflow.completed() {
            let outputs = std::mem::take(&mut workflow.outputs)
                .into_iter()
                .map(|(id, output)| (id, output.reference.unwrap()))
                .collect();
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
        let workflow = &self.runs[&run].workflow;
        let mut queued = [false; MAX_TASKS];
        for &(owner, task) in &self.ready {
            if owner == run {
                queued[task] = true;
            }
        }
        for (index, task) in workflow.definition.tasks.iter().enumerate() {
            if !queued[index]
                && !workflow.outputs.contains_key(&task.id)
                && task.ready(&workflow.outputs)
            {
                self.ready.push((run, index));
            }
        }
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
                let workflow = &self.runs[id].workflow;
                let definition = &workflow.definition;
                (
                    definition.priority,
                    workflow.tails[&definition.tasks[*task].id],
                )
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
            attempt: None,
        });
        if self.runs[&run].journal.is_some() {
            self.save(run, Barrier::Launch, actions);
        } else {
            actions.push(self.invoke());
        }
        true
    }

    fn invoke(&self) -> (u32, Action) {
        let grant = self.active.as_ref().unwrap();
        let run = grant.run;
        let state = &self.runs[&run];
        let workflow = &state.workflow;
        let task = &workflow.definition.tasks[grant.task];
        let step = workflow.definition.step(&task.id, &workflow.rounds);
        let bindings = task
            .dependencies
            .iter()
            .map(|id| (id.clone(), workflow.outputs[id].reference.unwrap()))
            .collect();
        let durable = state.journal.as_ref().map(|journal| Context {
            attempt: grant.attempt.clone().unwrap(),
            revision: journal.revision,
            metadata: journal.metadata.clone(),
        });
        (
            run,
            Action::Invoke {
                callback: step.callback.to_owned(),
                invocation: grant.invocation,
                bindings,
                iteration: step.iteration.unwrap_or_else(initial_iteration),
                failures: step.failures(),
                durable,
            },
        )
    }
}
