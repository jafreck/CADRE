use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use cadre_runtime::CheckFailure;
use cadre_runtime::admission::{Admission, Permit, Rejected, Wake};
use cadre_runtime::execution::{AgentOutcome, Effective, Execution, Status, Update};
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

pub const OUTPUT_CHUNK: usize = 32768;

#[derive(Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Data {
    Stdout { base64: String },
    Stderr { base64: String },
    Agent { update: Update },
}

pub enum Work {
    Verify,
    Check(Vec<Launch>),
    Exec(Launch),
    Agent(Launch, Agent, bool),
}

struct Pending {
    work: Work,
    sandbox: Arc<Sandbox>,
    tx: Writer,
    effective: Effective,
}

#[derive(Default)]
struct Job {
    invocation: Option<u32>,
    cancel: Option<oneshot::Sender<()>>,
    pending: Option<Box<Pending>>,
}

enum Completed {
    Process(io::Result<(Execution, u32)>),
    Checked(io::Result<Verification>),
    Workspace(Box<Workspace>, io::Result<Info>),
}

#[derive(Default)]
pub struct Jobs {
    live: BTreeMap<u32, Job>,
    workers: JoinSet<(u32, Completed)>,
    pub sandbox: Option<Arc<Sandbox>>,
    pub workspace: Option<Workspace>,
    // One aggregate per invocation. Only a completed worker can populate it.
    check: Option<(u32, Option<Verification>)>,
}

impl Jobs {
    pub fn manage(&mut self, id: u32, operation: Operation, invocation: Option<u32>) -> Vec<Reply> {
        if self.active() {
            return vec![invalid(id, "BUSY", "workspace in use")];
        }
        let Some(mut workspace) = self.workspace.take() else {
            return vec![invalid(id, "NOT_AUTHORIZED", "no workspace grant")];
        };
        self.live.insert(
            id,
            Job {
                invocation,
                ..Default::default()
            },
        );
        // Keep exclusive ownership through the Git operation, even on cancellation.
        self.workers.spawn(async move {
            let result = workspace.apply(operation).await;
            (id, Completed::Workspace(Box::new(workspace), result))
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
        let (owner, report) = self.check.as_ref()?;
        if *owner == invocation {
            report.clone()
        } else {
            None
        }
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
        tx: Writer,
    ) -> Vec<Reply> {
        let Some(sandbox) = self
            .sandbox
            .clone()
            .or_else(|| self.workspace.as_ref().and_then(Workspace::sandbox))
        else {
            return vec![invalid(
                id,
                "NOT_AUTHORIZED",
                "session has no sandbox grant",
            )];
        };
        let check = matches!(work, Work::Check(_));
        if check
            && self
                .check
                .as_ref()
                .is_some_and(|(owner, _)| Some(*owner) == invocation)
        {
            return vec![invalid(
                id,
                "DUPLICATE_CHECK",
                "submit one check group per callback",
            )];
        }
        let (slots, quota, effective) = match &work {
            Work::Agent(launch, options, _) => {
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
            Work::Check(commands) => (commands.len(), None, None),
            _ => (1, None, None),
        };
        let mut job = Job {
            invocation,
            ..Default::default()
        };
        match admission.request(now, id, slots, quota) {
            Ok(Permit::Run) => job.cancel = Some(self.spawn(id, work, sandbox, tx, effective)),
            Ok(Permit::Wait) => {
                job.pending = Some(Box::new(Pending {
                    work,
                    sandbox,
                    tx,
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
            self.check = Some((invocation.expect("checked invocation"), None));
        }
        self.live.insert(id, job);
        Vec::new()
    }

    fn spawn(
        &mut self,
        id: u32,
        work: Work,
        sandbox: Arc<Sandbox>,
        tx: Writer,
        effective: Option<Effective>,
    ) -> oneshot::Sender<()> {
        let (cancel, stop) = oneshot::channel();
        let grant = effective.map(|policy| (Instant::now(), policy));
        self.workers.spawn(async move {
            let done = match work {
                Work::Check(commands) => Completed::Checked(check(sandbox, commands, stop).await),
                _ => Completed::Process(execute(sandbox, work, id, stop, tx, grant).await),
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
                tx,
                mut effective,
            } = *self.live.get_mut(&id).unwrap().pending.take().unwrap();
            let status = match wake {
                Wake::Run { remaining_ms } => {
                    effective.timeout_ms = remaining_ms;
                    let cancel = self.spawn(id, work, sandbox, tx, Some(effective));
                    self.live.get_mut(&id).unwrap().cancel = Some(cancel);
                    continue;
                }
                Wake::Cancelled => Status::Cancelled,
                Wake::TimedOut => Status::TimedOut,
            };
            break (id, Completed::Process(Ok(unlaunched(effective, status))));
        };
        let job = self.live.remove(&id).unwrap();
        let hint = match &result {
            Completed::Process(Ok((outcome, _))) => {
                outcome.report.agent.as_ref().and_then(|a| a.retry_after_ms)
            }
            _ => None,
        };
        admission.finish(clock.elapsed().as_millis() as u64, id, hint);
        let (outcome, mut seq) = match result {
            Completed::Workspace(manager, info) => {
                self.workspace = Some(*manager);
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
                self.check = Some((invocation, Some(verification.clone())));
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
        let mut frames = Vec::new();
        for (bytes, stdout) in [(&outcome.stdout, true), (&outcome.stderr, false)] {
            for chunk in bytes.chunks(OUTPUT_CHUNK) {
                let base64 = STANDARD.encode(chunk);
                seq += 1;
                let data = if stdout {
                    Data::Stdout { base64 }
                } else {
                    Data::Stderr { base64 }
                };
                frames.push(Reply::Stream { id, seq, data });
            }
        }
        frames.push(Reply::Ok {
            id,
            result: ResultBody::Executed {
                execution: Box::new(outcome.report),
                invocation: job.invocation,
            },
        });
        Ok(frames)
    }
}

async fn check(
    sandbox: Arc<Sandbox>,
    mut commands: Vec<Launch>,
    mut stop: oneshot::Receiver<()>,
) -> io::Result<Verification> {
    if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Ok(Verification {
            failures: (0..commands.len())
                .map(|index| CheckFailure {
                    index: index as u8,
                    reason: "Cancelled".into(),
                })
                .collect(),
        });
    }
    for command in &mut commands {
        if command.writable == Some(true) || command.network == Some(true) {
            return Err(io::Error::other("checks must be offline and read-only"));
        }
        command.writable = Some(false);
        command.network = Some(false);
        sandbox.resolve(command)?;
    }
    let mut children = JoinSet::new();
    let mut cancels = Vec::new();
    for (index, command) in commands.into_iter().enumerate() {
        let sandbox = sandbox.clone();
        let (cancel, signal) = oneshot::channel();
        cancels.push(cancel);
        children.spawn(async move {
            let report = sandbox.exec(command, Some(signal)).await?.report;
            Ok::<_, io::Error>((report.status != Status::Completed).then(|| CheckFailure {
                index: index as u8,
                reason: match (report.status, report.exit_code) {
                    (Status::Failed, Some(code)) => format!("exit {code}"),
                    (status, _) => format!("{status:?}"),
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
    Ok(Verification { failures })
}

fn unlaunched(effective: Effective, status: Status) -> (Execution, u32) {
    (
        Execution::unlaunched(effective, status, Some(AgentOutcome::default())),
        0,
    )
}

async fn execute(
    sandbox: Arc<Sandbox>,
    work: Work,
    id: u32,
    mut stop: oneshot::Receiver<()>,
    tx: Writer,
    grant: Option<(Instant, Effective)>,
) -> io::Result<(Execution, u32)> {
    let mut seq = 0;
    let execution = match work {
        Work::Check(_) => unreachable!(),
        Work::Verify => Execution {
            report: sandbox.verify().await?,
            stdout: vec![],
            stderr: vec![],
        },
        Work::Exec(launch) => sandbox.exec(launch, Some(stop)).await?,
        Work::Agent(mut launch, agent, stream) => {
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
            let (events, mut updates) = tokio::sync::mpsc::channel(MAX_UPDATES);
            let (outcome, written) = tokio::join!(
                sandbox.agent(launch, agent, stream.then_some(events), Some(stop)),
                async {
                    while let Some(update) = updates.recv().await {
                        seq += 1;
                        write(
                            &tx,
                            Reply::Stream {
                                id,
                                seq,
                                data: Data::Agent { update },
                            },
                        )?;
                    }
                    Ok::<_, io::Error>(())
                }
            );
            written?;
            outcome?
        }
    };
    Ok((execution, seq))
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
        let result = check(sandbox(), vec![command; 3], stop).await.unwrap();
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
        let (tx, _rx) = mpsc::sync_channel(1);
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
                Work::Agent(launch, agent, false),
                tx.clone(),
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
