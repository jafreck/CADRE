use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use cadre_runtime::CheckFailure;
use cadre_runtime::admission::{Admission, Permit, Rejected, Wake};
use cadre_runtime::execution::{AgentOutcome, Effective, Execution, Status};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedRwLockReadGuard, RwLock, oneshot};
use tokio::task::JoinSet;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyCheck {
    name: String,
    failure: Option<String>,
}

#[derive(Default)]
pub struct Checks {
    pub commands: Vec<Launch>,
    pub policies: Vec<PolicyCheck>,
    pub advisory: Vec<u8>,
    pub candidate: Option<(String, Arc<Mutex<Workspace>>)>,
}

impl Checks {
    async fn revision(&self) -> io::Result<Option<String>> {
        let Some((id, manager)) = &self.candidate else {
            return Ok(None);
        };
        let info = manager
            .lock()
            .await
            .apply(Operation::Inspect {}, Some(id))
            .await?;
        if !info.clean {
            return Err(io::Error::other("verification requires a clean candidate"));
        }
        Ok(Some(info.head))
    }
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
    effective: Effective,
}

#[derive(Default)]
struct Job {
    invocation: Option<u32>,
    cancel: Option<oneshot::Sender<()>>,
    pending: Option<Box<Pending>>,
    _lease: Option<OwnedRwLockReadGuard<Arc<Sandbox>>>,
}

enum Completed {
    Process(io::Result<Box<Execution>>),
    Checked(io::Result<Verification>),
    Workspace(io::Result<Info>, Option<Arc<Sandbox>>),
}

#[derive(Default)]
pub struct Jobs {
    live: BTreeMap<u32, Job>,
    workers: JoinSet<(u32, Completed)>,
    pub sandbox: Option<Arc<Sandbox>>,
    pub workspace: Option<Arc<Mutex<Workspace>>>,
    leases: BTreeMap<String, Arc<RwLock<Arc<Sandbox>>>>,
    // One aggregate per invocation. Only a completed worker can populate it.
    checks: BTreeMap<u32, Option<Verification>>,
    failed_agents: BTreeMap<u32, (&'static str, Option<u32>)>,
    agent_calls: BTreeMap<u32, usize>,
}

impl Jobs {
    pub fn manage(
        &mut self,
        id: u32,
        operation: Operation,
        invocation: Option<u32>,
        lease_id: Option<String>,
    ) -> Vec<Reply> {
        if self.live.len() >= 64 {
            return vec![invalid(id, "BUSY", "too many pending operations")];
        }
        let Some(workspace) = self.workspace.clone() else {
            return vec![invalid(id, "NOT_AUTHORIZED", "no workspace grant")];
        };
        let access = if let Some(key) = &lease_id {
            let lock = if matches!(operation, Operation::Release {}) {
                self.leases.remove(key)
            } else {
                self.leases.get(key).cloned()
            };
            let Some(lock) = lock else {
                return vec![invalid(id, "WORKSPACE_FAILED", "unknown or released lease")];
            };
            Some(lock)
        } else {
            None
        };
        self.live.insert(
            id,
            Job {
                invocation,
                ..Default::default()
            },
        );
        // Drain this lease before taking the short Git mutation lock. Jobs
        // using other leases keep running, even while release is waiting.
        self.workers.spawn(async move {
            let _exclusive = match access {
                Some(lock) => Some(lock.write_owned().await),
                None => None,
            };
            let mut manager = workspace.lock().await;
            let result = manager.apply(operation, lease_id.as_deref()).await;
            let sandbox = result
                .as_ref()
                .ok()
                .filter(|_| lease_id.is_none())
                .and_then(|info| manager.sandbox(&info.lease_id));
            (id, Completed::Workspace(result, sandbox))
        });
        vec![]
    }
    pub fn active(&self) -> bool {
        !self.live.is_empty()
    }

    pub fn owns(&self, invocation: u32) -> bool {
        self.live
            .values()
            .any(|job| job.invocation == Some(invocation))
    }

    pub fn verification(&self, invocation: u32) -> Option<Verification> {
        self.checks.get(&invocation)?.clone()
    }

    pub fn agent_failure(&self, invocation: u32) -> Option<(&'static str, Option<u32>)> {
        let failure = *self.failed_agents.get(&invocation)?;
        // A grant containing several calls cannot safely retry just one.
        Some(if self.agent_calls.get(&invocation) == Some(&1) {
            failure
        } else {
            ("MULTIPLE_AGENT_CALLS", None)
        })
    }

    pub fn retire(&mut self, invocation: u32) {
        self.checks.remove(&invocation);
        self.failed_agents.remove(&invocation);
        self.agent_calls.remove(&invocation);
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
        work: Work,
        lease_id: Option<&str>,
    ) -> Vec<Reply> {
        let access = if let Some(key) = lease_id {
            let Some(lock) = self.leases.get(key) else {
                return vec![invalid(id, "WORKSPACE_FAILED", "unknown or released lease")];
            };
            let Ok(guard) = lock.clone().try_read_owned() else {
                return vec![invalid(id, "BUSY", "workspace mutation pending")];
            };
            Some(guard)
        } else {
            None
        };
        let Some(sandbox) = access.as_deref().cloned().or_else(|| self.sandbox.clone()) else {
            return vec![invalid(
                id,
                "NOT_AUTHORIZED",
                "session has no sandbox grant",
            )];
        };
        let check = matches!(work, Work::Check(_));
        if check && invocation.is_some_and(|i| self.checks.contains_key(&i)) {
            return vec![invalid(
                id,
                "DUPLICATE_CHECK",
                "submit one check group per callback",
            )];
        }
        let (slots, quota, effective) = match &work {
            Work::Agent(launch, options) => {
                if let Some(owner) = invocation {
                    *self.agent_calls.entry(owner).or_default() += 1;
                }
                let Ok(effective) = sandbox.resolve(launch) else {
                    return vec![invalid(
                        id,
                        "LAUNCH_REJECTED",
                        "agent launch outside policy or missing executable",
                    )];
                };
                let quota = options
                    .quota_key
                    .as_deref()
                    .map(|key| (key, effective.timeout_ms));
                (1, quota, Some(effective))
            }
            Work::Check(group) => {
                let size = group.commands.len() + group.policies.len();
                let valid = |s: &str| !s.trim().is_empty() && s.len() <= 128;
                if !(1..=16).contains(&size)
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
                (slots, None, None)
            }
            Work::Exec(launch) => (1 + launch.services.len(), None, None),
            Work::Verify => (1, None, None),
        };
        let mut job = Job {
            invocation,
            _lease: access,
            ..Default::default()
        };
        // The application evaluated policy checks under its existing callback
        // grant. Only the confined commands require process admission.
        let permit = if check && slots == 0 {
            Ok(Permit::Run)
        } else {
            admission.request(now, id, slots, quota)
        };
        match permit {
            Ok(Permit::Run) => job.cancel = Some(self.spawn(id, work, sandbox, effective)),
            Ok(Permit::Wait) => {
                job.pending = Some(Box::new(Pending {
                    work,
                    sandbox,
                    effective: effective.expect("agent quota"),
                }));
            }
            Err(reason) => {
                let (code, message) = match reason {
                    Rejected::InvalidGroup => (
                        "INVALID_REQUEST",
                        "expected a nonempty check group within the process limit",
                    ),
                    Rejected::Busy => ("BUSY", "process or waiter limit reached"),
                    Rejected::QuotaLimit => ("QUOTA_LIMIT", "invalid or excessive quota keys"),
                };
                return vec![invalid(id, code, message)];
            }
        }
        if check {
            self.checks
                .insert(invocation.expect("checked invocation"), None);
        }
        self.live.insert(id, job);
        Vec::new()
    }

    fn spawn(
        &mut self,
        id: u32,
        work: Work,
        sandbox: Arc<Sandbox>,
        effective: Option<Effective>,
    ) -> oneshot::Sender<()> {
        let (cancel, stop) = oneshot::channel();
        let grant = effective.map(|policy| (Instant::now(), policy));
        self.workers.spawn(async move {
            let done = match work {
                Work::Check(group) => Completed::Checked(check(sandbox, group, stop).await),
                _ => Completed::Process(execute(sandbox, work, stop, grant).await.map(Box::new)),
            };
            (id, done)
        });
        cancel
    }

    pub async fn next(
        &mut self,
        admission: &mut Admission,
        clock: Instant,
    ) -> io::Result<Vec<Reply>> {
        let (id, result) = loop {
            let at = admission.wake_at();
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
            let Pending {
                work,
                sandbox,
                mut effective,
            } = *self.live.get_mut(&id).unwrap().pending.take().unwrap();
            let status = match wake {
                Wake::Run { remaining_ms } => {
                    effective.timeout_ms = remaining_ms;
                    let cancel = self.spawn(id, work, sandbox, Some(effective));
                    self.live.get_mut(&id).unwrap().cancel = Some(cancel);
                    continue;
                }
                Wake::Cancelled => Status::Cancelled,
                Wake::TimedOut => Status::TimedOut,
            };
            break (
                id,
                Completed::Process(Ok(Box::new(unlaunched(effective, status)))),
            );
        };
        let job = self.live.remove(&id).unwrap();
        let hint = match &result {
            Completed::Process(Ok(outcome)) => {
                outcome.report.agent.as_ref().and_then(|a| a.retry_after_ms)
            }
            _ => None,
        };
        admission.finish(clock.elapsed().as_millis() as u64, id, hint);
        let outcome = match result {
            Completed::Workspace(info, sandbox) => {
                if let (Ok(lease), Some(sandbox)) = (&info, sandbox) {
                    self.leases
                        .insert(lease.lease_id.clone(), Arc::new(RwLock::new(sandbox)));
                }
                return Ok(vec![match info {
                    Ok(workspace) => Reply::Ok {
                        id,
                        result: ResultBody::Workspace { workspace },
                    },
                    Err(e) => invalid(
                        id,
                        "WORKSPACE_FAILED",
                        match e.kind() {
                            io::ErrorKind::NotFound => "missing checkout or Git metadata",
                            _ => "checkout, lease, branch or expected revision check failed",
                        },
                    ),
                }]);
            }
            Completed::Checked(Ok(verification)) => {
                let invocation = job.invocation.expect("checked invocation");
                self.checks.insert(invocation, Some(verification.clone()));
                return Ok(vec![Reply::Ok {
                    id,
                    result: ResultBody::Checked {
                        verification,
                        invocation,
                    },
                }]);
            }
            Completed::Process(Ok(result)) => result,
            _ => {
                return Ok(vec![invalid(
                    id,
                    "EXECUTION_FAILED",
                    "confinement, policy, launch or teardown failed",
                )]);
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
            self.failed_agents
                .entry(owner)
                .or_insert((code, agent.retry_after_ms));
        }
        Ok(vec![Reply::Ok {
            id,
            result: ResultBody::Executed {
                execution: Box::new(outcome.report),
                invocation: job.invocation,
                stdout: STANDARD.encode(outcome.stdout),
                stderr: STANDARD.encode(outcome.stderr),
            },
        }])
    }
}

async fn check(
    sandbox: Arc<Sandbox>,
    mut group: Checks,
    mut stop: oneshot::Receiver<()>,
) -> io::Result<Verification> {
    if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Ok(Verification {
            failures: (0..group.commands.len())
                .map(|index| CheckFailure {
                    index: index as u8,
                    reason: "Cancelled".into(),
                    log: None,
                    policy: None,
                })
                .collect(),
            ..Default::default()
        });
    }
    let revision = group.revision().await?;
    for command in &mut group.commands {
        if command.writable == Some(true) || command.network == Some(true) {
            return Err(io::Error::other("checks must be offline and read-only"));
        }
        command.writable = Some(false);
        command.network = Some(false);
        sandbox.resolve(command)?;
    }
    let mut children = JoinSet::new();
    let mut cancels = Vec::new();
    let count = group.commands.len();
    for (index, command) in group.commands.drain(..).enumerate() {
        let sandbox = sandbox.clone();
        let (cancel, signal) = oneshot::channel();
        cancels.push(cancel);
        children.spawn(async move {
            let report = sandbox.exec(command, Some(signal)).await?.report;
            if report.log.as_ref().is_some_and(|log| !log.complete) {
                return Err(io::Error::other("required command log incomplete"));
            }
            Ok::<_, io::Error>((report.status != Status::Completed).then(|| CheckFailure {
                index: index as u8,
                log: report.log,
                policy: None,
                reason: match (report.service_error, report.status, report.exit_code) {
                    (Some(error), _, _) => error.to_string(),
                    (_, Status::Failed, Some(code)) => format!("exit {code}"),
                    (_, status, _) => format!("{status:?}"),
                },
            }))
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
    let mut failures = vec![];
    for result in results {
        if let Some(failure) = result?? {
            failures.push(failure);
        }
    }
    failures.sort_unstable_by_key(|failure| failure.index);
    if group.revision().await? != revision {
        return Err(io::Error::other("candidate changed during verification"));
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
    let (advisories, failures) = failures
        .into_iter()
        .partition(|f| group.advisory.contains(&f.index));
    Ok(Verification {
        failures,
        advisories,
        revision,
    })
}

fn unlaunched(effective: Effective, status: Status) -> Execution {
    Execution::unlaunched(effective, status, Some(AgentOutcome::default()))
}

async fn execute(
    sandbox: Arc<Sandbox>,
    work: Work,
    mut stop: oneshot::Receiver<()>,
    grant: Option<(Instant, Effective)>,
) -> io::Result<Execution> {
    let execution = match work {
        Work::Check(_) => unreachable!(),
        Work::Verify => Execution {
            report: sandbox.verify().await?,
            stdout: vec![],
            stderr: vec![],
        },
        Work::Exec(launch) => sandbox.exec(launch, Some(stop)).await?,
        Work::Agent(mut launch, agent) => {
            // A grant can race a stop or expire before the worker's first poll.
            let (granted, effective) = grant.expect("agent grant");
            if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                return Ok(unlaunched(effective, Status::Cancelled));
            }
            let elapsed = granted.elapsed().as_millis();
            if elapsed >= u128::from(effective.timeout_ms) {
                return Ok(unlaunched(effective, Status::TimedOut));
            }
            launch.timeout_ms = Some(effective.timeout_ms - elapsed as u32);
            sandbox.agent(launch, agent, Some(stop)).await?
        }
    };
    Ok(execution)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn stopped_and_expired_agents_settle_without_launching() {
        let mut jobs = Jobs {
            sandbox: Some(sandbox()),
            ..Jobs::default()
        };
        let mut admission = Admission::default();
        admission.request(0, 1, 1, Some(("a", 1000))).unwrap();
        admission.finish(0, 1, Some(100));
        for id in [2, 3, 4] {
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
                assert!(admission.wake_at().is_none());
                jobs.cancel(&mut admission, Some(id), None);
            }
            assert!(jobs.owns(id));
            let replies = jobs.next(&mut admission, clock).await.unwrap();
            let [
                Reply::Ok {
                    id: settled,
                    result:
                        ResultBody::Executed {
                            execution,
                            invocation,
                            ..
                        },
                },
            ] = replies.as_slice()
            else {
                panic!("expected one terminal agent reply");
            };
            assert_eq!(*settled, id);
            assert_eq!(*invocation, Some(id));
            assert_eq!(execution.status, expected);
            assert!(!execution.agent.as_ref().unwrap().launched);
            assert!(!jobs.owns(id));
        }
        assert!(!jobs.active());
    }
}
