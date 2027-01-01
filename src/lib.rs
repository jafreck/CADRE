//! Deterministic, single-slot scheduler. The host keeps native values under their
//! producing invocation IDs; the scheduler only ever moves references.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub type Bindings = BTreeMap<String, u32>;

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    pub dependencies: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum Input {
    Start {
        priority: i32,
        tasks: Vec<Task>,
    },
    Respond {
        run: u32,
        invocation: u32,
        error: Option<String>,
    },
    Cancel(u32),
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum Outcome {
    Completed { outputs: Bindings },
    Failed { invocation: u32, message: String },
    Cancelled,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Action {
    Invoke {
        callback: String,
        invocation: u32,
        bindings: Bindings,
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

struct Run {
    priority: i32,
    pending: Vec<Task>,
    tails: BTreeMap<String, usize>,
    outputs: Bindings,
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
        })
    }
}

struct Grant {
    run: u32,
    invocation: u32,
    callback: String,
    cancelled: bool,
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
    /// Session teardown retires the entire lane; no further grants are possible.
    pub fn shutdown(self) -> Vec<(u32, Action)> {
        let mut actions = Vec::new();
        if let Some(grant) = self.active.filter(|g| !g.cancelled) {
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
            Input::Start { priority, tasks } => {
                if self.runs.len() >= 64 || self.last_run >= u32::MAX / 64 {
                    return Err("scheduler run limit reached");
                }
                let state = Run::new(priority, tasks)?;
                self.last_run += 1;
                self.runs.insert(self.last_run, state);
                self.enqueue(self.last_run);
                self.last_run
            }
            Input::Cancel(run) => {
                if run == 0 || run > self.last_run {
                    return Err("unknown run");
                }
                if let Some(grant) = self.active.as_mut().filter(|g| g.run == run) {
                    if !grant.cancelled {
                        grant.cancelled = true;
                        actions.push((
                            run,
                            Action::Cancel {
                                invocation: grant.invocation,
                            },
                        ));
                    }
                } else if self.runs.contains_key(&run) {
                    actions.push(self.finish(run, Outcome::Cancelled));
                }
                run
            }
            Input::Respond {
                run,
                invocation,
                error,
            } => {
                let grant = self
                    .active
                    .take_if(|g| (g.run, g.invocation) == (run, invocation))
                    .ok_or("unknown or settled invocation")?;
                if grant.cancelled {
                    actions.push(self.finish(run, Outcome::Cancelled));
                } else if let Some(message) = error {
                    actions.push(self.finish(
                        run,
                        Outcome::Failed {
                            invocation,
                            message,
                        },
                    ));
                } else {
                    let state = self.runs.get_mut(&run).unwrap();
                    state.outputs.insert(grant.callback, invocation);
                    if state.outputs.len() == state.tails.len() {
                        let outputs = std::mem::take(&mut state.outputs);
                        actions.push(self.finish(run, Outcome::Completed { outputs }));
                    } else {
                        self.enqueue(run);
                    }
                }
                run
            }
        };
        if self.active.is_none()
            && let Some(next) = self.grant()
        {
            actions.push(next);
        }
        Ok(Transition { run, actions })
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

    fn grant(&mut self) -> Option<(u32, Action)> {
        // max_by_key takes the last tie, so traverse newest first.
        let (index, _) = self
            .ready
            .iter()
            .enumerate()
            .rev()
            .max_by_key(|(_, (id, task))| {
                let state = &self.runs[id];
                (state.priority, state.tails[&task.id])
            })?;
        let (run, task) = self.ready.remove(index);
        let outputs = &self.runs[&run].outputs;
        let bindings = task
            .dependencies
            .into_iter()
            .map(|id| {
                let value = outputs[&id];
                (id, value)
            })
            .collect();
        self.last_invocation += 1;
        let invocation = self.last_invocation;
        self.active = Some(Grant {
            run,
            invocation,
            callback: task.id.clone(),
            cancelled: false,
        });
        Some((
            run,
            Action::Invoke {
                callback: task.id,
                invocation,
                bindings,
            },
        ))
    }
}
