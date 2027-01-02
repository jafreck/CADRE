use super::engine::{Event, Response, invalid};
use crate::admission::{Admission, Permit, Rejected, Wake};
use crate::execution::{Agent, AgentOutcome, Effective, Execution, Launch, Sandbox, Status};
use crate::workspace::{Access, Info, Operation, Workspace};
use crate::{CheckFailure, CommandSettlement, Completion, Input, Verification};
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyCheck {
    pub name: String,
    pub failure: Option<String>,
}

#[derive(Default)]
pub struct Checks {
    pub commands: Vec<Launch>,
    pub policies: Vec<PolicyCheck>,
    pub advisory: Vec<u8>,
}

pub enum Work {
    Verify,
    Check(Checks),
    Exec(Launch),
    Agent(Launch, Agent),
}

struct Pending {
    work: Work,
    sandbox: Arc<Sandbox>,
    effective: Option<Effective>,
    timeout_ms: u32,
}

impl Pending {
    fn interrupted(self, status: Status) -> Completed {
        match self.work {
            Work::Check(group) => Completed::Checked(Ok(group.interrupted(status))),
            Work::Verify => Completed::ProbeStopped(status),
            Work::Exec(_) | Work::Agent(..) => {
                Completed::Process(Ok(Box::new(Execution::unlaunched(
                    self.effective.expect("resolved launch"),
                    status,
                    matches!(self.work, Work::Agent(..)).then(AgentOutcome::default),
                ))))
            }
        }
    }
}

#[derive(Default)]
struct Job {
    release: bool,
    invocation: Option<u32>,
    cancel: Option<oneshot::Sender<()>>,
    pending: Option<Box<Pending>>,
    access: Option<Arc<Access>>,
}

enum Completed {
    Process(io::Result<Box<Execution>>),
    ProbeStopped(Status),
    Checked(io::Result<Verification>),
    Workspace(io::Result<Info>),
}

#[derive(Default)]
enum CheckState {
    #[default]
    Unused,
    Submitted,
    Report(Verification),
}

#[derive(Default)]
struct Invocation {
    run: u32,
    pending: usize,
    draining: bool,
    check: CheckState,
    agent_calls: usize,
    agent_failure: Option<(&'static str, Option<u32>)>,
}

#[derive(Default)]
pub struct Jobs {
    releasing: usize,
    live: BTreeMap<u32, Job>,
    workers: JoinSet<(u32, Completed)>,
    pub sandbox: Option<Arc<Sandbox>>,
    pub workspace: Option<Arc<Workspace>>,
    scopes: BTreeMap<u32, Invocation>,
}

impl Jobs {
    pub fn register(&mut self, invocation: u32, run: u32) {
        self.scopes.insert(
            invocation,
            Invocation {
                run,
                ..Default::default()
            },
        );
    }

    pub fn draining(&self, invocation: u32) -> bool {
        self.scopes
            .get(&invocation)
            .is_some_and(|scope| scope.draining)
    }

    pub fn owner(&self, invocation: u32) -> Option<u32> {
        self.scopes
            .get(&invocation)
            .filter(|s| !s.draining)
            .map(|s| s.run)
    }

    pub fn begin_drain(&mut self, invocation: u32) {
        self.scopes.get_mut(&invocation).unwrap().draining = true;
    }

    pub fn drained(&mut self) -> Option<(u32, u32)> {
        let (&id, scope) = self
            .scopes
            .iter()
            .find(|(_, s)| s.draining && s.pending == 0)?;
        let run = scope.run;
        self.retire(id);
        Some((id, run))
    }

    fn track(&mut self, id: u32, job: Job) {
        if job.release {
            self.releasing += 1;
        }
        if let Some(owner) = job.invocation {
            self.scopes.get_mut(&owner).unwrap().pending += 1;
        }
        self.live.insert(id, job);
    }

    pub fn manage(
        &mut self,
        id: u32,
        operation: Operation,
        invocation: Option<u32>,
        lease_id: Option<String>,
    ) -> Vec<Event> {
        let Some(workspace) = self.workspace.clone() else {
            return vec![invalid(id, "NOT_AUTHORIZED", "no workspace grant")];
        };
        let (cancel, stop) = oneshot::channel();
        self.track(
            id,
            Job {
                release: matches!(operation, Operation::Release {}),
                invocation,
                cancel: Some(cancel),
                ..Default::default()
            },
        );
        self.workers.spawn(async move {
            let result = workspace
                .apply_cancellable(operation, lease_id.as_deref(), stop)
                .await;
            (id, Completed::Workspace(result))
        });
        vec![]
    }
    pub fn active(&self) -> bool {
        !self.live.is_empty()
    }

    pub fn pending(&self) -> usize {
        self.live.len() - self.releasing
    }

    pub fn releasing(&self) -> usize {
        self.releasing
    }

    pub fn owns(&self, invocation: u32) -> bool {
        self.scopes.get(&invocation).is_some_and(|s| s.pending > 0)
    }

    pub fn response(
        &self,
        run: u32,
        invocation: u32,
        agent_failure: bool,
        error: Option<String>,
        output: Option<Completion>,
    ) -> Input {
        let scope = self.scopes.get(&invocation);
        let verification = match scope.map(|s| &s.check) {
            Some(CheckState::Report(report)) => Some(report.clone()),
            _ => None,
        };
        let check_error = verification.as_ref().and_then(|v| v.error_code);
        let failure = scope.and_then(|s| {
            // A grant containing several calls cannot safely retry just one.
            let failure = s.agent_failure?;
            Some(if s.agent_calls == 1 {
                failure
            } else {
                ("MULTIPLE_AGENT_CALLS", None)
            })
        });
        if let Some((code, retry_after_ms)) =
            failure.filter(|_| check_error.is_none() && agent_failure && error.is_some())
        {
            Input::AgentFailed {
                run,
                invocation,
                code: code.into(),
                retry_after_ms,
            }
        } else {
            Input::Respond {
                run,
                invocation,
                error: check_error
                    .map(String::from)
                    .or(error)
                    .or_else(|| failure.map(|(code, _)| code.into())),
                output,
                verification,
            }
        }
    }

    pub fn retire(&mut self, invocation: u32) {
        self.scopes.remove(&invocation);
    }

    pub fn cancel(
        &mut self,
        admission: &mut Admission,
        request: Option<u32>,
        invocation: Option<u32>,
    ) {
        for (id, job) in &mut self.live {
            if request.is_none_or(|r| r == *id)
                && invocation.is_none_or(|i| job.invocation == Some(i))
            {
                admission.cancel(*id);
                if let Some(stop) = job.cancel.take() {
                    let _ = stop.send(());
                }
            }
        }
    }

    pub fn start(
        &mut self,
        admission: &mut Admission,
        now: u64,
        id: u32,
        invocation: Option<u32>,
        mut work: Work,
        lease_id: Option<&str>,
    ) -> Vec<Event> {
        let access = if let Some(key) = lease_id {
            let Some(manager) = self.workspace.as_ref() else {
                return vec![invalid(id, "WORKSPACE_FAILED", "unknown or released lease")];
            };
            match manager.access(key) {
                Ok(guard) => Some(Arc::new(guard)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return vec![invalid(id, "BUSY", "workspace mutation pending")];
                }
                Err(_) => {
                    return vec![invalid(id, "WORKSPACE_FAILED", "unknown or released lease")];
                }
            }
        } else {
            None
        };
        let Some(sandbox) = access
            .as_deref()
            .map(Access::sandbox)
            .or_else(|| self.sandbox.clone())
        else {
            return vec![invalid(
                id,
                "NOT_AUTHORIZED",
                "session has no sandbox grant",
            )];
        };
        let check = matches!(work, Work::Check(_));
        if check && invocation.is_some_and(|i| !matches!(self.scopes[&i].check, CheckState::Unused))
        {
            return vec![invalid(
                id,
                "DUPLICATE_CHECK",
                "submit one check group per callback",
            )];
        }
        let (slots, quota, timeout_ms, effective) = match &mut work {
            Work::Agent(launch, options) => {
                if let Some(owner) = invocation {
                    self.scopes.get_mut(&owner).unwrap().agent_calls += 1;
                }
                let Ok(effective) = sandbox.resolve(launch) else {
                    return vec![invalid(
                        id,
                        "LAUNCH_REJECTED",
                        "agent launch outside policy or missing executable",
                    )];
                };
                (
                    1,
                    options.quota_key.as_deref(),
                    effective.timeout_ms,
                    Some(effective),
                )
            }
            Work::Check(group) => {
                let size = group.commands.len() + group.policies.len();
                let valid = |s: &str| !s.trim().is_empty() && s.len() <= 128;
                if !(1..=crate::MAX_CHECKS).contains(&size)
                    || group.advisory.iter().any(|&i| usize::from(i) >= size)
                    || group
                        .policies
                        .iter()
                        .any(|p| !valid(&p.name) || p.failure.as_deref().is_some_and(|s| !valid(s)))
                {
                    return vec![invalid(
                        id,
                        "INVALID_REQUEST",
                        "expected a nonempty group of named checks",
                    )];
                }
                let slots = group
                    .commands
                    .iter()
                    .map(|command| 1 + command.services.len())
                    .sum();
                let Ok(timeout_ms) = group.prepare(&sandbox) else {
                    return vec![invalid(id, "EXECUTION_FAILED", "invalid command policy")];
                };
                (slots, None, timeout_ms, None)
            }
            Work::Exec(launch) => {
                let Ok(effective) = sandbox.resolve(launch) else {
                    return vec![invalid(id, "EXECUTION_FAILED", "invalid command policy")];
                };
                (
                    1 + launch.services.len(),
                    None,
                    effective.timeout_ms,
                    Some(effective),
                )
            }
            Work::Verify => (1, None, 5000, None),
        };
        let mut job = Job {
            invocation,
            access,
            ..Default::default()
        };
        // The application evaluated policy checks under its existing callback
        // grant. Only the confined commands require process admission.
        let permit = if check && slots == 0 {
            Ok(Permit::Run)
        } else {
            admission.request(now, id, slots, timeout_ms, quota)
        };
        let pending = Pending {
            work,
            sandbox,
            effective,
            timeout_ms,
        };
        match permit {
            Ok(Permit::Run) => {
                job.cancel = Some(self.spawn(id, pending, timeout_ms, job.access.clone()))
            }
            Ok(Permit::Wait) => {
                job.pending = Some(Box::new(pending));
            }
            Err(reason) => {
                let (code, message) = match reason {
                    Rejected::InvalidGroup => (
                        "INVALID_REQUEST",
                        "expected a nonempty check group within the process limit",
                    ),
                    Rejected::Busy => ("BUSY", "duplicate process request"),
                    Rejected::QuotaLimit => ("QUOTA_LIMIT", "invalid quota key"),
                };
                return vec![invalid(id, code, message)];
            }
        }
        if check {
            self.scopes
                .get_mut(&invocation.expect("checked invocation"))
                .unwrap()
                .check = CheckState::Submitted;
        }
        self.track(id, job);
        Vec::new()
    }

    fn spawn(
        &mut self,
        id: u32,
        pending: Pending,
        remaining_ms: u32,
        access: Option<Arc<Access>>,
    ) -> oneshot::Sender<()> {
        let (cancel, mut stop) = oneshot::channel();
        let started =
            Instant::now() - Duration::from_millis((pending.timeout_ms - remaining_ms).into());
        let source = access.zip(self.workspace.clone());
        self.workers.spawn(async move {
            // A grant can race a stop or expire before the worker's first poll.
            if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                return (id, pending.interrupted(Status::Cancelled));
            }
            let elapsed = started.elapsed().as_millis();
            if elapsed >= u128::from(pending.timeout_ms) {
                return (id, pending.interrupted(Status::TimedOut));
            }
            let Pending {
                work,
                sandbox,
                timeout_ms,
                ..
            } = pending;
            let remaining = timeout_ms - elapsed as u32;
            let done = match (work, source) {
                (Work::Check(group), Some((access, workspace))) => {
                    let result = async {
                        if group.commands.is_empty() {
                            let revision = workspace.verification_revision(&access).await?;
                            let mut report = check(sandbox, group, stop, started).await?;
                            report.revision = Some(revision);
                            return Ok(report);
                        }
                        let (lease, pinned) = workspace.verification(&access).await?;
                        let checked = check(pinned, group, stop, started).await;
                        let released = workspace
                            .apply(Operation::Release {}, Some(&lease.lease_id))
                            .await;
                        let mut report = checked?;
                        if released.is_err() {
                            report.error_code.get_or_insert("TEARDOWN_FAILED");
                        }
                        report.revision = Some(lease.head);
                        Ok(report)
                    }
                    .await;
                    Completed::Checked(result)
                }
                (Work::Check(group), None) => {
                    Completed::Checked(check(sandbox, group, stop, started).await)
                }
                (work, _) => {
                    Completed::Process(execute(sandbox, work, stop, remaining).await.map(Box::new))
                }
            };
            (id, done)
        });
        cancel
    }

    pub async fn next(
        &mut self,
        admission: &mut Admission,
        clock: Instant,
    ) -> io::Result<(Option<u32>, Event)> {
        let (id, result) = loop {
            let at = admission.wake_at(clock.elapsed().as_millis() as u64);
            // Consume completed hints before a simultaneous timer. Each promotion is
            // installed synchronously, so dropping next() never loses a job or a reply.
            tokio::select! {
                biased;
                done = self.workers.join_next(), if !self.workers.is_empty() => {
                    break done.expect("active worker")?;
                }
                () = async {
                    let deadline = clock + Duration::from_millis(at.unwrap());
                    if deadline > Instant::now() {
                        tokio::time::sleep_until(deadline.into()).await;
                    }
                }, if at.is_some() => {}
            }
            let Some((id, wake)) = admission.advance(clock.elapsed().as_millis() as u64) else {
                continue;
            };
            let job = self.live.get_mut(&id).unwrap();
            let pending = *job.pending.take().unwrap();
            let status = match wake {
                Wake::Run { remaining_ms } => {
                    let access = job.access.clone();
                    let cancel = self.spawn(id, pending, remaining_ms, access);
                    self.live.get_mut(&id).unwrap().cancel = Some(cancel);
                    continue;
                }
                Wake::Cancelled => Status::Cancelled,
                Wake::TimedOut => Status::TimedOut,
            };
            break (id, pending.interrupted(status));
        };
        let job = self.live.remove(&id).unwrap();
        if job.release {
            self.releasing -= 1;
        }
        let handle = job.invocation.map(|owner| {
            let scope = self.scopes.get_mut(&owner).unwrap();
            scope.pending -= 1;
            scope.run
        });
        let hint = match &result {
            Completed::Process(Ok(outcome)) => {
                outcome.report.agent.as_ref().and_then(|a| a.retry_after_ms)
            }
            _ => None,
        };
        admission.finish(clock.elapsed().as_millis() as u64, id, hint);
        let outcome = match result {
            Completed::ProbeStopped(status) => {
                let code = if status == Status::Cancelled {
                    "CANCELLED"
                } else {
                    "TIMED_OUT"
                };
                return Ok((handle, invalid(id, code, "confinement probe not started")));
            }
            Completed::Workspace(info) => {
                return Ok((
                    handle,
                    match info {
                        Ok(workspace) => Event::ok(id, Response::Workspace { workspace }),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => invalid(
                            id,
                            "CANCELLED",
                            "workspace operation cancelled before mutation",
                        ),
                        Err(e) => invalid(
                            id,
                            "WORKSPACE_FAILED",
                            match e.kind() {
                                io::ErrorKind::NotFound => "missing checkout or Git metadata",
                                _ => "checkout, lease, branch or expected revision check failed",
                            },
                        ),
                    },
                ));
            }
            Completed::Checked(Ok(verification)) => {
                let invocation = job.invocation.expect("checked invocation");
                self.scopes.get_mut(&invocation).unwrap().check =
                    CheckState::Report(verification.clone());
                return Ok((
                    handle,
                    Event::ok(
                        id,
                        Response::Checked {
                            verification,
                            invocation,
                        },
                    ),
                ));
            }
            Completed::Process(Ok(result)) => result,
            _ => {
                return Ok((
                    handle,
                    invalid(
                        id,
                        "EXECUTION_FAILED",
                        "confinement, policy, launch or teardown failed",
                    ),
                ));
            }
        };
        if let (Some(owner), Some(agent)) = (job.invocation, &outcome.report.agent)
            && outcome.report.status != Status::Completed
        {
            let code = if agent.recording_error {
                "RECORDING_FAILED"
            } else if agent.cleanup_error {
                "TEARDOWN_FAILED"
            } else {
                agent.error_code.unwrap_or("AGENT_FAILED")
            };
            self.scopes
                .get_mut(&owner)
                .unwrap()
                .agent_failure
                .get_or_insert((code, agent.retry_after_ms));
        }
        Ok((
            handle,
            Event::ok(
                id,
                Response::Executed {
                    execution: outcome,
                    invocation: job.invocation,
                },
            ),
        ))
    }
}

impl Checks {
    fn prepare(&mut self, sandbox: &Sandbox) -> io::Result<u32> {
        let mut timeout_ms = u32::MAX;
        for command in &mut self.commands {
            if command.writable == Some(true) || command.network == Some(true) {
                return Err(io::Error::other("checks must be offline and read-only"));
            }
            command.writable = Some(false);
            command.network = Some(false);
            let effective = sandbox.resolve(command)?;
            command.timeout_ms = Some(effective.timeout_ms);
            timeout_ms = timeout_ms.min(effective.timeout_ms);
        }
        Ok(timeout_ms)
    }

    fn interrupted(&self, status: Status) -> Verification {
        Verification {
            // With no command settlements, an empty report would imply convergence.
            error_code: self.commands.is_empty().then_some("CANCELLED"),
            failures: (0..self.commands.len())
                .map(|index| CheckFailure {
                    index: index as u8,
                    reason: format!("{status:?}"),
                    log: None,
                    policy: None,
                })
                .collect(),
            commands: self
                .commands
                .iter()
                .map(|_| CommandSettlement {
                    status,
                    exit_code: None,
                    service_error: None,
                    diagnostic: None,
                    log: None,
                })
                .collect(),
            ..Default::default()
        }
    }
}

async fn check(
    sandbox: Arc<Sandbox>,
    mut group: Checks,
    mut stop: oneshot::Receiver<()>,
    started: Instant,
) -> io::Result<Verification> {
    if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Ok(group.interrupted(Status::Cancelled));
    }
    // Workspace verification may also consume time. Never start a partial group.
    let elapsed = started.elapsed().as_millis();
    for command in &mut group.commands {
        let timeout_ms = command.timeout_ms.expect("prepared command");
        if elapsed >= u128::from(timeout_ms) {
            return Ok(group.interrupted(Status::TimedOut));
        }
        command.timeout_ms = Some(timeout_ms - elapsed as u32);
    }
    let mut children = JoinSet::new();
    let mut cancels = Vec::new();
    let count = group.commands.len();
    for (index, command) in group.commands.drain(..).enumerate() {
        let sandbox = sandbox.clone();
        let (cancel, signal) = oneshot::channel();
        cancels.push(cancel);
        children.spawn(async move {
            (
                index,
                sandbox
                    .exec(command, Some(signal))
                    .await
                    .map(|exec| exec.report),
            )
        });
    }
    // Never drop a sibling's reaping future, even on a launch or teardown error.
    let mut results = Vec::new();
    while !children.is_empty() {
        tokio::select! {
            biased;
            _ = &mut stop, if !cancels.is_empty() => {
                for cancel in cancels.drain(..) {
                    let _ = cancel.send(());
                }
            }
            done = children.join_next() => results.push(done.unwrap()),
        }
    }
    let mut results = results.into_iter().collect::<Result<Vec<_>, _>>()?;
    results.sort_unstable_by_key(|(index, _)| *index);
    let mut verification = Verification::default();
    let mut failures = vec![];
    for (index, result) in results {
        let command = match result {
            Ok(report) => CommandSettlement {
                status: report.status,
                exit_code: report.exit_code,
                service_error: report.service_error,
                diagnostic: report.diagnostic,
                log: report.log,
            },
            Err(_) => {
                // Setup failed before a report was available. Still return
                // the other commands' settlements in declaration order.
                verification.error_code.get_or_insert("EXECUTION_FAILED");
                CommandSettlement {
                    status: Status::Failed,
                    exit_code: None,
                    service_error: None,
                    diagnostic: None,
                    log: None,
                }
            }
        };
        if command.log.as_ref().is_some_and(|log| !log.complete) {
            verification.error_code = Some("RECORDING_FAILED");
        }
        if command.status != Status::Completed {
            failures.push(CheckFailure {
                index: index as u8,
                log: command.log.clone(),
                policy: None,
                reason: match (command.service_error, command.status, command.exit_code) {
                    (Some(error), _, _) => error.to_string(),
                    (_, Status::Failed, Some(code)) => format!("exit {code}"),
                    (_, status, _) => format!("{status:?}"),
                },
            });
        }
        verification.commands.push(command);
    }
    for (index, policy) in group.policies.into_iter().enumerate() {
        if let Some(reason) = policy.failure {
            failures.push(CheckFailure {
                index: (count + index) as u8,
                policy: Some(policy.name),
                reason,
                log: None,
            });
        }
    }
    (verification.advisories, verification.failures) = failures
        .into_iter()
        .partition(|f| group.advisory.contains(&f.index));
    Ok(verification)
}

async fn execute(
    sandbox: Arc<Sandbox>,
    mut work: Work,
    stop: oneshot::Receiver<()>,
    remaining: u32,
) -> io::Result<Execution> {
    if let Work::Exec(launch) | Work::Agent(launch, _) = &mut work {
        launch.timeout_ms = Some(remaining);
    }
    let execution = match work {
        Work::Check(_) => unreachable!(),
        Work::Verify => Execution {
            report: sandbox.verify_with_timeout(remaining, Some(stop)).await?,
            stdout: vec![],
            stderr: vec![],
        },
        Work::Exec(launch) => sandbox.exec(launch, Some(stop)).await?,
        Work::Agent(launch, agent) => sandbox.agent(launch, agent, Some(stop)).await?,
    };
    Ok(execution)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::execution::Policy;

    fn sandbox() -> Arc<Sandbox> {
        Sandbox::new(Policy {
            root: std::env::current_dir().unwrap(),
            ..Default::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn cancelled_group_never_opens_the_working_directory() {
        let mut command = Launch::new("/usr/bin/true", [] as [&str; 0]);
        command.directory = Some("Cargo.toml".into());
        let (cancel, stop) = oneshot::channel();
        cancel.send(()).unwrap();
        let result = check(
            sandbox(),
            Checks {
                commands: vec![command; 3],
                ..Default::default()
            },
            stop,
            Instant::now(),
        )
        .await
        .unwrap();
        let reasons: Vec<_> = result
            .failures
            .iter()
            .map(|f| (f.index, f.reason.as_str()))
            .collect();
        assert_eq!(
            reasons,
            [(0, "Cancelled"), (1, "Cancelled"), (2, "Cancelled")]
        );
    }

    #[tokio::test]
    async fn saturated_commands_and_checks_settle_without_launching() {
        let mut jobs = Jobs {
            sandbox: Some(sandbox()),
            ..Jobs::default()
        };
        let mut admission = Admission::default();
        admission
            .request(0, 1, crate::PROCESS_LIMIT, 1000, None)
            .unwrap();
        let mut command = Launch::new("/usr/bin/true", [] as [&str; 0]);
        command.timeout_ms = Some(50);
        let group = Checks {
            commands: vec![
                Launch::new("/usr/bin/true", [] as [&str; 0]),
                command.clone(),
            ],
            ..Default::default()
        };
        jobs.register(7, 9);
        assert!(
            jobs.start(&mut admission, 0, 2, Some(7), Work::Check(group), None)
                .is_empty()
        );
        assert!(
            jobs.start(&mut admission, 0, 3, None, Work::Exec(command), None)
                .is_empty()
        );
        assert!(jobs.workers.is_empty());
        jobs.cancel(&mut admission, Some(3), None);
        let clock = Instant::now() - Duration::from_millis(100);
        let (handle, reply) = jobs.next(&mut admission, clock).await.unwrap();
        assert_eq!(handle, None);
        let Event::Reply {
            id: 3,
            result: Ok(Response::Executed { execution, .. }),
        } = reply
        else {
            panic!("expected cancelled command");
        };
        assert_eq!(execution.report.status, Status::Cancelled);
        assert!(execution.report.agent.is_none() && execution.report.exit_code.is_none());

        assert!(jobs.owns(7));
        let (handle, reply) = jobs.next(&mut admission, clock).await.unwrap();
        assert_eq!(handle, Some(9));
        let Event::Reply {
            id: 2,
            result:
                Ok(Response::Checked {
                    invocation: 7,
                    verification,
                }),
        } = reply
        else {
            panic!("expected timed out check group");
        };
        assert_eq!(verification.failures.len(), 2);
        assert_eq!(verification.commands.len(), 2);
        assert!(
            verification
                .commands
                .iter()
                .all(|c| c.status == Status::TimedOut && c.exit_code.is_none())
        );
        assert!(!jobs.owns(7) && !jobs.active());
    }

    #[tokio::test]
    async fn stopped_and_expired_agents_settle_without_launching() {
        let mut jobs = Jobs {
            sandbox: Some(sandbox()),
            ..Jobs::default()
        };
        let mut admission = Admission::default();
        admission.request(0, 1, 1, 1000, Some("a")).unwrap();
        admission.finish(0, 1, Some(100));
        for id in [2, 3, 4] {
            jobs.register(id, 1);
            let mut launch = Launch::new("/usr/bin/true", [] as [&str; 0]);
            launch.timeout_ms = (id != 4).then_some(50);
            let agent = Agent {
                quota_key: Some("a".into()),
                ..Default::default()
            };
            let replies = jobs.start(
                &mut admission,
                0,
                id,
                Some(id),
                Work::Agent(launch, agent),
                None,
            );
            assert!(replies.is_empty());
        }
        jobs.cancel(&mut admission, None, Some(2));
        let clock = Instant::now() - Duration::from_millis(100);
        for (id, expected) in [
            (2, Status::Cancelled),
            (3, Status::TimedOut),
            (4, Status::Cancelled),
        ] {
            if id == 4 {
                // Interrupt next after the grant but before the spawned task's first poll.
                tokio::select! {
                    biased;
                    _ = jobs.next(&mut admission, clock) => panic!("worker already finished"),
                    () = std::future::ready(()) => {}
                }
                assert!(admission.wake_at(100).is_none());
                jobs.cancel(&mut admission, Some(id), None);
            }
            assert!(jobs.owns(id));
            let (handle, reply) = jobs.next(&mut admission, clock).await.unwrap();
            assert_eq!(handle, Some(1));
            let Event::Reply {
                id: settled,
                result:
                    Ok(Response::Executed {
                        execution,
                        invocation,
                    }),
            } = &reply
            else {
                panic!("expected one terminal agent reply");
            };
            assert_eq!(*settled, id);
            assert_eq!(*invocation, Some(id));
            assert_eq!(execution.report.status, expected);
            assert!(!execution.report.agent.as_ref().unwrap().launched);
            assert!(!jobs.owns(id));
        }
        assert!(!jobs.active());
    }
}
