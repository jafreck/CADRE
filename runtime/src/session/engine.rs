use super::jobs::{self, Jobs, PolicyCheck, Work};
use crate::execution::{Agent, Execution, Launch, Policy, Sandbox};
use crate::workspace::{Info, Operation, Workspace};
use crate::{Action, Completion, Input, Scheduler, Task, Verification, VerificationLoop};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Deserialize, JsonSchema)]
#[schemars(inline)]
#[serde(
    tag = "method",
    content = "params",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Command {
    #[serde(rename = "workspace.apply")]
    Workspace {
        operation: Operation,
        invocation: Option<u32>,
        lease_id: Option<String>,
    },
    #[serde(rename = "sandbox.check")]
    Check {
        commands: Vec<Launch>,
        #[serde(default)]
        policies: Vec<PolicyCheck>,
        #[serde(default)]
        advisory: Vec<u8>,
        invocation: u32,
        lease_id: Option<String>,
    },
    #[serde(rename = "runtime.stop")]
    Stop { request_id: u32 },
    #[serde(rename = "sandbox.verify")]
    Verify {
        invocation: Option<u32>,
        lease_id: Option<String>,
    },
    #[serde(rename = "sandbox.exec")]
    Exec {
        launch: Launch,
        invocation: Option<u32>,
        lease_id: Option<String>,
    },
    #[serde(rename = "agent.run")]
    Agent {
        launch: Launch,
        agent: Agent,
        invocation: Option<u32>,
        lease_id: Option<String>,
    },
    #[serde(rename = "runtime.cancel")]
    Cancel { handle_id: u32 },
    #[serde(rename = "graph.plan")]
    Plan {
        tasks: Vec<Task>,
        #[serde(default)]
        loops: Vec<VerificationLoop>,
    },
    #[serde(skip)]
    Built {
        handle_id: u32,
        expansion: String,
        child_scope: u32,
        decision: Option<crate::Decision>,
        tasks: Vec<Task>,
        error: Option<String>,
    },
    #[serde(rename = "graph.pause")]
    Pause { handle_id: u32 },
    #[serde(rename = "graph.resume")]
    Resume { handle_id: u32 },
    #[serde(rename = "graph.start")]
    Start {
        priority: i32,
        tasks: Vec<Task>,
        #[serde(default)]
        loops: Vec<VerificationLoop>,
        #[serde(default)]
        await_completion: bool,
        #[serde(default)]
        observe_attempts: bool,
    },
    #[serde(rename = "graph.respond")]
    Respond {
        handle_id: u32,
        invocation: u32,
        #[serde(default)]
        agent_failure: bool,
        #[serde(default)]
        approval_failed: bool,
        error: Option<String>,
        output: Option<Completion>,
    },
    #[serde(rename = "graph.acknowledge")]
    Acknowledge {
        handle_id: u32,
        invocation: u32,
        success: bool,
    },
}

impl Command {
    fn launches(&mut self) -> &mut [Launch] {
        match self {
            Self::Agent { launch, .. } | Self::Exec { launch, .. } => std::slice::from_mut(launch),
            Self::Check { commands, .. } => commands,
            _ => &mut [],
        }
    }

    /// Invalid timeouts must reach policy validation unchanged.
    pub fn admission_budget(&mut self) -> Option<u32> {
        let mut launches = self.launches().iter();
        let first = launches.next()?.timeout()?;
        launches.try_fold(first, |ms, launch| Some(ms.min(launch.timeout()?)))
    }

    pub fn charge_wait(&mut self, elapsed_ms: u32) -> Result<(), Problem> {
        if elapsed_ms != 0
            && let Some(ms) = self.admission_budget()
        {
            if elapsed_ms >= ms {
                return Err(Problem::runtime("TIMED_OUT", "timed out before admission"));
            }
            for launch in self.launches() {
                launch.timeout_ms = Some(launch.timeout().unwrap() - elapsed_ms);
            }
        }
        Ok(())
    }

    pub fn needs_admission(&self) -> bool {
        match self {
            Self::Workspace { operation, .. } => !matches!(operation, Operation::Release {}),
            Self::Agent { .. } | Self::Exec { .. } | Self::Verify { .. } | Self::Check { .. } => {
                true
            }
            _ => false,
        }
    }

    /// Invocation whose lifetime bounds this operation, if any.
    pub fn owner(&self) -> Option<u32> {
        match self {
            Self::Workspace {
                operation: Operation::Release {},
                ..
            } => None,
            Self::Exec { invocation, .. }
            | Self::Verify { invocation, .. }
            | Self::Agent { invocation, .. }
            | Self::Workspace { invocation, .. } => *invocation,
            Self::Check { invocation, .. } => Some(*invocation),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct GraphPlan {
    pub order: Vec<String>,
    pub tails: BTreeMap<String, u32>,
}

#[derive(Debug)]
pub enum Response {
    Executed {
        execution: Box<Execution>,
        invocation: Option<u32>,
    },
    Checked {
        verification: Verification,
        invocation: u32,
    },
    Workspace {
        workspace: Info,
    },
    Started {
        handle_id: u32,
    },
    Planned {
        plan: GraphPlan,
    },
    Accepted {},
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub struct Problem {
    pub domain: &'static str,
    pub code: &'static str,
    pub message: &'static str,
}

impl Problem {
    pub(super) fn runtime(code: &'static str, message: &'static str) -> Self {
        Self {
            domain: "runtime",
            code,
            message,
        }
    }
}

#[derive(Debug)]
pub enum Event {
    Reply {
        id: u32,
        result: Result<Response, Problem>,
    },
    Action {
        handle_id: u32,
        event: Action,
    },
}

impl Event {
    pub(super) fn ok(id: u32, response: Response) -> Self {
        Self::Reply {
            id,
            result: Ok(response),
        }
    }
}

pub(super) fn invalid(id: u32, code: &'static str, message: &'static str) -> Event {
    Event::Reply {
        id,
        result: Err(Problem::runtime(code, message)),
    }
}

pub(super) fn validate_grants(policy: Option<&Policy>, repository: bool) -> Result<(), Problem> {
    if (policy.is_some() || repository) && !crate::execution::CONFINEMENT_SUPPORTED {
        return Err(Problem::runtime(
            "UNSUPPORTED_PLATFORM",
            "confinement and Git workspaces are unavailable on this platform; omit policy and repository for host callbacks",
        ));
    }
    if let Some(bytes) = policy.and_then(|p| p.max_result_bytes)
        && !(1..=super::MAX_RESULT_BYTES).contains(&bytes)
    {
        return Err(Problem::runtime("INVALID_POLICY", "invalid result budget"));
    }
    Ok(())
}

/// A single session's scheduler, grants, and asynchronous operations.
pub struct Engine {
    clock: Instant,
    scheduler: Scheduler,
    jobs: Jobs,
    last_id: u32,
    closed: bool,
}

impl Engine {
    pub fn new(
        lanes: Option<BTreeMap<String, u32>>,
        policy: Option<Policy>,
        repository: Option<PathBuf>,
    ) -> Result<Self, Problem> {
        Self::with_limits(lanes, policy, repository, crate::Limits::default())
    }

    pub fn with_limits(
        lanes: Option<BTreeMap<String, u32>>,
        policy: Option<Policy>,
        repository: Option<PathBuf>,
        limits: crate::Limits,
    ) -> Result<Self, Problem> {
        validate_grants(policy.as_ref(), repository.is_some())?;
        let mut scheduler = Scheduler::with_limits(limits)
            .map_err(|message| Problem::runtime("INVALID_LIMITS", message))?;
        if let Some(lanes) = lanes {
            scheduler
                .set_lanes(lanes)
                .map_err(|message| Problem::runtime("INVALID_LANES", message))?;
        }
        let mut jobs = Jobs::default();
        if let Some(repo) = repository {
            let policy = policy.ok_or_else(|| {
                Problem::runtime("INVALID_POLICY", "workspace requires sandbox policy")
            })?;
            let workspace = Workspace::new(repo, policy)
                .map_err(|_| Problem::runtime("INVALID_POLICY", "invalid workspace grant"))?;
            jobs.workspace = Some(std::sync::Arc::new(workspace));
        } else if let Some(policy) = policy {
            jobs.sandbox = Some(Sandbox::new(policy).map_err(|_| {
                Problem::runtime("INVALID_POLICY", "invalid sandbox authorization")
            })?);
        }
        Ok(Self {
            clock: Instant::now(),
            scheduler,
            jobs,
            last_id: 0,
            closed: false,
        })
    }

    fn now(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    /// Submit a command with an increasing positive ID. A deferred job returns
    /// no events here; drive `next` to receive its reply.
    pub fn submit(&mut self, id: u32, command: Command) -> Vec<Event> {
        if self.closed {
            return vec![invalid(id, "CLOSED", "session is closed")];
        }
        if id <= self.last_id {
            return vec![invalid(
                id,
                "REQUEST_ID",
                "expected increasing positive request IDs",
            )];
        }
        self.last_id = id;
        let now = self.now();
        // SDKs wait before submitting. Bound a raw client that ignores the window.
        if command.needs_admission()
            && self.jobs.pending() >= self.scheduler.limits.admission_window()
        {
            return vec![invalid(id, "BUSY", "session admission window exceeded")];
        }
        // Cleanup remains available after the owning callback is cancelled.
        if let Command::Workspace {
            operation: Operation::Release {},
            lease_id,
            ..
        } = command
        {
            if self.jobs.releasing() >= self.scheduler.limits.max_pending() {
                return vec![invalid(id, "BUSY", "session cleanup window exceeded")];
            }
            return self.jobs.manage(id, Operation::Release {}, None, lease_id);
        }
        let owner = command.owner();
        if owner.is_some_and(|i| {
            !self
                .jobs
                .owner(i)
                .is_some_and(|run| self.scheduler.active_in(run, i))
        }) {
            return vec![invalid(id, "STALE_INVOCATION", "invocation is not active")];
        }
        let mut start_job = |work, lease: Option<String>| {
            self.jobs.start(
                &mut self.scheduler.admission,
                now,
                id,
                owner,
                work,
                lease.as_deref(),
            )
        };
        let starting = matches!(command, Command::Start { .. });
        let responding = match &command {
            Command::Respond { invocation, .. } => Some(*invocation),
            _ => None,
        };
        let input = match command {
            Command::Plan { tasks, loops } => {
                return vec![match self.scheduler.plan(tasks, loops) {
                    Ok((order, tails)) => Event::ok(
                        id,
                        Response::Planned {
                            plan: GraphPlan { order, tails },
                        },
                    ),
                    Err(message) => invalid(id, "INVALID_GRAPH", message),
                }];
            }
            Command::Stop { request_id } => {
                if request_id == 0 || request_id >= id {
                    return vec![invalid(id, "REQUEST_ID", "unknown stop target")];
                }
                self.jobs
                    .cancel(&mut self.scheduler.admission, Some(request_id), None);
                return vec![Event::ok(id, Response::Accepted {})];
            }
            Command::Workspace {
                operation,
                lease_id,
                ..
            } => {
                return self.jobs.manage(id, operation, owner, lease_id);
            }
            Command::Verify { lease_id, .. } => return start_job(Work::Verify, lease_id),
            Command::Check {
                commands,
                policies,
                advisory,
                lease_id,
                ..
            } => {
                let checks = jobs::Checks {
                    commands,
                    policies,
                    advisory,
                };
                return start_job(Work::Check(checks), lease_id);
            }
            Command::Exec {
                launch, lease_id, ..
            } => return start_job(Work::Exec(launch), lease_id),
            Command::Agent {
                launch,
                agent,
                lease_id,
                ..
            } => return start_job(Work::Agent(launch, agent), lease_id),
            Command::Start {
                priority,
                tasks,
                loops,
                await_completion,
                observe_attempts,
            } => Input::Start {
                priority,
                tasks,
                loops,
                await_completion,
                observe_attempts,
            },
            Command::Respond { invocation, .. } if self.jobs.draining(invocation) => {
                return vec![invalid(id, "STALE_INVOCATION", "callback already returned")];
            }
            Command::Acknowledge {
                handle_id,
                invocation,
                success,
            } => Input::Acknowledged {
                run: handle_id,
                invocation,
                success,
            },
            Command::Cancel { handle_id } => Input::Cancel(handle_id),
            Command::Pause { handle_id } => Input::Pause(handle_id),
            Command::Resume { handle_id } => Input::Resume(handle_id),
            Command::Built {
                handle_id,
                expansion,
                child_scope,
                decision,
                tasks,
                error,
            } => {
                if self
                    .scheduler
                    .pending_scope(handle_id)
                    .is_some_and(|expected| child_scope != expected)
                {
                    return vec![invalid(id, "REJECTED", "unexpected child scope")];
                }
                Input::Built {
                    run: handle_id,
                    expansion,
                    decision,
                    tasks,
                    error,
                }
            }
            Command::Respond {
                handle_id,
                invocation,
                agent_failure,
                approval_failed,
                error,
                output,
            } => {
                if error.as_ref().is_some_and(|s| s.len() > 4096) {
                    return vec![invalid(
                        id,
                        "ERROR_LIMIT",
                        "callback errors must fit 4096 bytes",
                    )];
                }
                if self.jobs.owns(invocation) {
                    if let Err(message) = self.scheduler.check_active(handle_id, invocation) {
                        return vec![invalid(id, "STALE_INVOCATION", message)];
                    }
                    self.jobs.begin_drain(invocation);
                    self.jobs
                        .cancel(&mut self.scheduler.admission, None, Some(invocation));
                    return vec![Event::ok(id, Response::Accepted {})];
                }
                if approval_failed {
                    Input::ApprovalFailed {
                        run: handle_id,
                        invocation,
                        message: error.unwrap_or_else(|| "Attempt approval failed".into()),
                    }
                } else {
                    self.jobs
                        .response(handle_id, invocation, agent_failure, error, output)
                }
            }
        };
        match self.scheduler.advance(now, input) {
            Ok(t) => {
                if let Some(invocation) = responding {
                    self.jobs.retire(invocation);
                }
                let result = if starting {
                    Response::Started { handle_id: t.run }
                } else {
                    Response::Accepted {}
                };
                let mut events = vec![Event::ok(id, result)];
                self.actions(&mut events, t.actions);
                events
            }
            Err(message) => vec![Event::Reply {
                id,
                result: Err(Problem {
                    domain: "graph",
                    code: "REJECTED",
                    message,
                }),
            }],
        }
    }

    fn settled(&mut self, events: &mut Vec<Event>) -> io::Result<()> {
        let now = self.now();
        while let Some((invocation, run)) = self.jobs.drained() {
            let input = Input::Respond {
                run,
                invocation,
                output: None,
                verification: None,
                error: Some("Callback returned with unfinished runtime operations".into()),
            };
            let transition = self
                .scheduler
                .advance(now, input)
                .map_err(io::Error::other)?;
            self.actions(events, transition.actions);
        }
        Ok(())
    }

    fn actions(&mut self, events: &mut Vec<Event>, actions: Vec<(u32, Action)>) {
        for (handle_id, event) in actions {
            if let Action::Invoke { invocation, .. } = &event {
                self.jobs.register(*invocation, handle_id);
            }
            if let Action::Cancel { invocation } = &event {
                // A return was already acknowledged. Only its Rust jobs remain.
                if self.jobs.draining(*invocation) {
                    continue;
                }
                self.jobs
                    .cancel(&mut self.scheduler.admission, None, Some(*invocation));
            }
            events.push(Event::Action { handle_id, event });
        }
    }

    /// Wait for a timer or job. This is cancellation safe and stays pending
    /// when no work is scheduled.
    pub async fn next(&mut self) -> io::Result<Vec<Event>> {
        self.next_batch().await.map(|(_, events)| events)
    }

    // Preserve the job's run for adapters that order bulk replies by handle.
    pub(super) async fn next_batch(&mut self) -> io::Result<(Option<u32>, Vec<Event>)> {
        let wake = self.scheduler.wake_at();
        tokio::select! {
            () = async {
                let deadline = self.clock + Duration::from_millis(wake.unwrap());
                tokio::time::sleep_until(deadline.into()).await;
            }, if wake.is_some() => {
                let step = self.scheduler.advance(self.now(), Input::Tick).map_err(io::Error::other)?;
                let mut events = Vec::new();
                self.actions(&mut events, step.actions);
                Ok((None, events))
            }
            reply = self.jobs.next(&mut self.scheduler.admission, self.clock), if self.jobs.active() => {
                let (handle, reply) = reply?;
                let mut events = vec![reply];
                self.settled(&mut events)?;
                Ok((handle, events))
            }
            else => std::future::pending().await,
        }
    }

    /// Cancel and reap jobs before closing workspace leases and retiring runs.
    pub async fn shutdown(&mut self) -> io::Result<Vec<Event>> {
        let mut events = Vec::new();
        let actions = self.shutdown_with(|_, reply| events.push(reply)).await?;
        events.extend(actions);
        Ok(events)
    }

    pub(super) async fn shutdown_with(
        &mut self,
        mut deliver: impl FnMut(Option<u32>, Event),
    ) -> io::Result<Vec<Event>> {
        self.closed = true;
        self.jobs.cancel(&mut self.scheduler.admission, None, None);
        while self.jobs.active() {
            let (handle, reply) = self
                .jobs
                .next(&mut self.scheduler.admission, self.clock)
                .await?;
            deliver(handle, reply);
        }
        if let Some(manager) = self.jobs.workspace.take() {
            manager.close().await?;
        }
        let actions = std::mem::take(&mut self.scheduler).shutdown();
        let mut events = Vec::new();
        self.actions(&mut events, actions);
        self.jobs = Jobs::default();
        Ok(events)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{Outcome, execution::Status};

    #[test]
    fn admission_preserves_distinct_deadlines_and_expires_the_group() {
        let launch = Launch::new("check", Vec::<String>::new());
        let mut command = Command::Check {
            commands: vec![
                launch.clone(),
                Launch {
                    timeout_ms: Some(10),
                    ..launch
                },
            ],
            invocation: 1,
            policies: vec![],
            advisory: vec![],
            lease_id: None,
        };
        command.charge_wait(4).unwrap();
        assert_eq!(
            command.launches()[0].timeout_ms,
            Some(crate::execution::DEFAULT_TIMEOUT_MS - 4)
        );
        assert_eq!(command.admission_budget(), Some(6));
        assert_eq!(command.charge_wait(6).unwrap_err().code, "TIMED_OUT");
    }

    fn with_pending_command() -> Engine {
        let policy = Policy {
            root: std::env::current_dir().unwrap(),
            ..Default::default()
        };
        let mut engine = Engine::new(None, Some(policy), None).unwrap();
        let start = Command::Start {
            priority: 0,
            tasks: vec![Task {
                id: "work".into(),
                dependencies: vec![],
                expand: false,
                scoped: false,
                control: None,
                lane: "default".into(),
                weight: 1,
                output_schema: None,
                retry: None,
            }],
            loops: vec![],
            await_completion: false,
            observe_attempts: false,
        };
        assert!(matches!(
            &engine.submit(1, start)[..],
            [
                Event::Reply {
                    result: Ok(Response::Started { handle_id: 1 }),
                    ..
                },
                Event::Action {
                    event: Action::Invoke { invocation: 1, .. },
                    ..
                }
            ]
        ));
        let exec = Command::Exec {
            launch: Launch::new("/usr/bin/true", [] as [&str; 0]),
            invocation: Some(1),
            lease_id: None,
        };
        assert!(engine.submit(2, exec).is_empty());
        engine
    }

    #[tokio::test]
    async fn interrupted_wait_delivers_job_before_failed_callback() {
        let mut engine = with_pending_command();
        let respond = Command::Respond {
            handle_id: 1,
            invocation: 1,
            agent_failure: false,
            approval_failed: false,
            error: None,
            output: None,
        };
        assert!(matches!(
            &engine.submit(3, respond)[..],
            [Event::Reply {
                id: 3,
                result: Ok(Response::Accepted {})
            }]
        ));
        tokio::select! {
            biased;
            _ = engine.next() => panic!("worker already polled"),
            () = std::future::ready(()) => {}
        }
        tokio::spawn(async move {
            let events = engine.next().await.unwrap();
            assert!(matches!(&events[..], [
                Event::Reply { id: 2, result: Ok(Response::Executed { execution, .. }) },
                Event::Action { handle_id: 1, event: Action::Finish { outcome: Outcome::Failed { .. } } }
            ] if execution.report.status == Status::Cancelled));
            tokio::select! {
                biased;
                _ = engine.next() => panic!("idle engine should stay pending"),
                () = std::future::ready(()) => {}
            }
            assert!(engine.shutdown().await.unwrap().is_empty());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_reaps_command_before_retiring_its_grant() {
        let mut engine = with_pending_command();
        let events = engine.shutdown().await.unwrap();
        assert!(matches!(&events[..], [
            Event::Reply { id: 2, result: Ok(Response::Executed { execution, .. }) },
            Event::Action { handle_id: 1, event: Action::Cancel { invocation: 1 } },
            Event::Action { handle_id: 1, event: Action::Finish { outcome: Outcome::Cancelled } }
        ] if execution.report.status == Status::Cancelled));
    }
}
