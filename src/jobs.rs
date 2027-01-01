use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use cadre_runtime::CheckFailure;
use cadre_runtime::execution::{AgentOutcome, Execution, Status, Update};
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

#[derive(Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Data {
    Stdout { base64: String },
    Stderr { base64: String },
    Agent { update: Update },
}

pub enum Work {
    Verify,
    Check(Box<[Launch; 2]>),
    Exec(Launch),
    Agent(Launch, Agent, bool),
}

struct Job {
    invocation: Option<u32>,
    cancel: Option<oneshot::Sender<()>>,
    key: Option<String>,
    processes: usize,
}

enum Completed {
    Process(io::Result<(Execution, u32)>),
    Checked(io::Result<Verification>),
    Workspace(Box<Workspace>, io::Result<Info>),
}

#[derive(Default)]
struct Cooldowns(BTreeMap<String, u64>);

impl Cooldowns {
    fn wait(&mut self, key: &str, now: u64) -> u64 {
        self.0.retain(|_, until| *until > now);
        self.0.get(key).map_or(0, |until| until - now)
    }

    fn record(&mut self, key: String, now: u64, delay: u32) {
        let until = self.0.entry(key).or_default();
        *until = (*until).max(now.saturating_add(delay.into()));
    }
}

#[derive(Default)]
pub struct Jobs {
    live: BTreeMap<u32, Job>,
    workers: JoinSet<(u32, Completed)>,
    cooldowns: Cooldowns,
    pub workspace: Option<Workspace>,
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
                cancel: None,
                key: None,
                processes: 0,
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

    pub fn cancel(&mut self, request: Option<u32>, invocation: Option<u32>) {
        for (id, job) in &mut self.live {
            if request.is_none_or(|r| r == *id)
                && invocation.is_none_or(|i| job.invocation == Some(i))
                && let Some(stop) = job.cancel.take()
            {
                let _ = stop.send(());
            }
        }
    }

    pub fn start(
        &mut self,
        now: u64,
        id: u32,
        invocation: Option<u32>,
        work: Work,
        sandbox: Arc<Sandbox>,
        tx: Writer,
    ) -> Vec<Reply> {
        if let Work::Agent(launch, _, _) = &work
            && sandbox.resolve(launch).is_err()
        {
            return vec![invalid(
                id,
                "LAUNCH_REJECTED",
                "agent launch outside policy or missing executable",
            )];
        }
        let processes = if matches!(work, Work::Check(_)) { 2 } else { 1 };
        if self.live.values().map(|j| j.processes).sum::<usize>() + processes > 4 {
            return vec![invalid(id, "BUSY", "process limit reached")];
        }
        let key = match &work {
            Work::Agent(_, options, _) => options.quota_key.clone(),
            _ => None,
        };
        let delay = key.as_ref().map_or(0, |k| self.cooldowns.wait(k, now));
        if let Some(k) = &key
            && (k.is_empty() || k.len() > 128 || delay == 0 && self.cooldowns.0.len() >= 64)
        {
            return vec![invalid(
                id,
                "QUOTA_LIMIT",
                "invalid or excessive quota keys",
            )];
        }
        let (cancel, stop) = oneshot::channel();
        self.live.insert(
            id,
            Job {
                invocation,
                cancel: Some(cancel),
                key,
                processes,
            },
        );
        self.workers.spawn(async move {
            let done = match work {
                Work::Check(commands) => Completed::Checked(check(&sandbox, *commands, stop).await),
                _ => Completed::Process(execute(sandbox, work, id, stop, delay, tx).await),
            };
            (id, done)
        });
        Vec::new()
    }

    pub async fn next(&mut self, clock: Instant) -> io::Result<Vec<Reply>> {
        let (id, result) = self.workers.join_next().await.expect("active worker")?;
        let job = self.live.remove(&id).unwrap();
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
                return Ok(vec![Reply::Ok {
                    id,
                    result: ResultBody::Checked { verification },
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
        if let Some(key) = job.key
            && let Some(delay) = outcome.report.agent.as_ref().and_then(|a| a.retry_after_ms)
        {
            self.cooldowns
                .record(key, clock.elapsed().as_millis() as u64, delay);
        }
        let mut frames = Vec::new();
        for (bytes, stdout) in [(&outcome.stdout, true), (&outcome.stderr, false)] {
            for chunk in bytes.chunks(32768) {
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
    sandbox: &Sandbox,
    mut commands: [Launch; 2],
    mut stop: oneshot::Receiver<()>,
) -> io::Result<Verification> {
    for command in &mut commands {
        if command.writable == Some(true) || command.network == Some(true) {
            return Err(io::Error::other("checks must be offline and read-only"));
        }
        command.writable = Some(false);
        command.network = Some(false);
        sandbox.resolve(command)?;
    }
    let [a, b] = commands;
    let (stop_a, rx_a) = oneshot::channel();
    let (stop_b, rx_b) = oneshot::channel();
    let pair = async { tokio::join!(sandbox.exec(a, Some(rx_a)), sandbox.exec(b, Some(rx_b))) };
    tokio::pin!(pair);
    let (a, b) = tokio::select! {
        result=&mut pair=>result,
        _=&mut stop=>{
            let _=stop_a.send(());
            let _=stop_b.send(());
            pair.await
        }
    };
    let mut failures = vec![];
    for (index, result) in [a?, b?].into_iter().enumerate() {
        let report = result.report;
        if report.status != Status::Completed {
            failures.push(CheckFailure {
                index: index as u8,
                reason: report.exit_code.map_or_else(
                    || format!("{:?}", report.status),
                    |code| format!("exit {code}"),
                ),
            });
        }
    }
    Ok(Verification { failures })
}

async fn execute(
    sandbox: Arc<Sandbox>,
    work: Work,
    id: u32,
    mut stop: oneshot::Receiver<()>,
    delay: u64,
    tx: Writer,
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
        Work::Agent(launch, agent, stream) => {
            let effective = sandbox.resolve(&launch)?;
            let wait = delay.min(effective.timeout_ms.into());
            let stopped = tokio::select! {
                biased;
                _=&mut stop=>true,
                _=tokio::time::sleep(Duration::from_millis(wait)), if wait>0=>false,
                _=std::future::ready(()), if wait==0=>false,
            };
            if stopped || wait >= effective.timeout_ms.into() {
                return Ok((
                    Execution {
                        stdout: vec![],
                        stderr: vec![],
                        report: Report {
                            effective,
                            status: if stopped {
                                Status::Cancelled
                            } else {
                                Status::TimedOut
                            },
                            exit_code: None,
                            stdout_truncated: false,
                            stderr_truncated: false,
                            proof: None,
                            agent: Some(AgentOutcome::default()),
                        },
                    },
                    0,
                ));
            }
            let mut launch = launch;
            launch.timeout_ms = Some(effective.timeout_ms - wait as u32);
            let (events, mut updates) = tokio::sync::mpsc::channel(32);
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
    #[test]
    fn hints_only_extend_the_same_key() {
        let mut cooldowns = Cooldowns::default();
        cooldowns.record("a".into(), 10, 1500);
        cooldowns.record("a".into(), 20, 1);
        assert_eq!(cooldowns.wait("b", 100), 0);
        assert_eq!(cooldowns.wait("a", 100), 1410);
        assert_eq!(cooldowns.wait("a", 1510), 0);
    }
}
