mod jobs;
mod transport;
use cadre_runtime::execution::{
    Agent, CAPTURE, DEFAULT_RESULT_BYTES, Launch, Policy, Report, Sandbox,
};
use cadre_runtime::workspace::{Info, Operation, Workspace};
use cadre_runtime::{Action, Completion, Durable, Input, Scheduler, Task, Values};
use cadre_runtime::{Verification, VerificationLoop};
use jobs::{Jobs, Work};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read};
use std::time::{Duration, Instant};
use transport::{Chunk, Outbox, RequestBuffer};

const LIMIT: usize = 64 * 1024;
const VERSION: u32 = 1;

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Request {
    Request {
        id: u32,
        #[serde(flatten)]
        call: Call,
    },
}

#[derive(Deserialize, JsonSchema)]
#[serde(
    tag = "method",
    content = "params",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Call {
    #[serde(rename = "runtime.hello")]
    Hello {
        protocol_version: u32,
        lanes: Option<BTreeMap<String, u32>>,
        snapshot_bytes: Option<usize>,
        policy: Option<Policy>,
        repository: Option<std::path::PathBuf>,
    },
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
        policies: Vec<jobs::PolicyCheck>,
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
    #[serde(rename = "runtime.close")]
    Close {},
    #[serde(rename = "runtime.cancel")]
    Cancel { handle_id: u32 },
    #[serde(rename = "graph.plan")]
    Plan { tasks: Vec<Task> },
    #[serde(rename = "graph.built")]
    Built {
        handle_id: u32,
        expansion: String,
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
        durable: Option<Box<Durable>>,
    },
    #[serde(rename = "graph.respond")]
    Respond {
        handle_id: u32,
        invocation: u32,
        #[serde(default)]
        agent_failure: bool,
        error: Option<String>,
        output: Option<Completion>,
    },
    #[serde(rename = "graph.flush")]
    Flush {
        handle_id: u32,
        invocation: u32,
        changes: Values,
    },
    #[serde(rename = "graph.saved")]
    Saved {
        handle_id: u32,
        revision: u32,
        committed: Option<u32>,
    },
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct StreamLimits {
    capture_bytes: usize,
    chunk_bytes: usize,
    result_bytes: usize,
    snapshot_bytes: usize,
    logical_bytes: usize,
    in_flight_bytes: usize,
}

#[derive(Serialize, JsonSchema)]
struct GraphPlan {
    order: Vec<String>,
    tails: BTreeMap<String, u32>,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
enum ResultBody {
    Hello {
        protocol_version: u32,
        max_frame_bytes: usize,
        stream_limits: StreamLimits,
        capabilities: Vec<&'static str>,
    },
    Executed {
        execution: Box<Report>,
        invocation: Option<u32>,
        stdout: String,
        stderr: String,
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

#[derive(Serialize, JsonSchema)]
struct Problem {
    domain: &'static str,
    code: &'static str,
    message: &'static str,
}

#[derive(Serialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Reply {
    Ok {
        id: u32,
        result: ResultBody,
    },
    Err {
        id: u32,
        error: Problem,
    },
    Event {
        handle_id: u32,
        seq: u32,
        event: Action,
    },
}

#[derive(JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
enum Frame {
    Request(Request),
    Reply(Reply),
    Chunk(Chunk),
}

fn invalid(id: u32, code: &'static str, message: &'static str) -> Reply {
    Reply::Err {
        id,
        error: Problem {
            domain: "runtime",
            code,
            message,
        },
    }
}

#[derive(Default)]
struct Session {
    hello: bool,
    closed: bool,
    last_id: u32,
    scheduler: Scheduler,
    sequences: BTreeMap<u32, u32>,
    jobs: Jobs,
}

impl Session {
    fn request(&mut self, now: u64, id: u32, call: Call, out: &mut Outbox) -> Vec<Reply> {
        if id <= self.last_id {
            return vec![invalid(
                id,
                "REQUEST_ID",
                "expected increasing positive request IDs",
            )];
        }
        self.last_id = id;
        if let Call::Hello {
            protocol_version,
            lanes,
            snapshot_bytes,
            policy,
            repository,
        } = call
        {
            if self.hello || protocol_version != VERSION {
                return vec![invalid(
                    id,
                    "VERSION_MISMATCH",
                    "expected a single protocol v1 hello",
                )];
            }
            let mut capabilities = vec!["tasks", "checkpoints", "lanes", "expansion"];
            let result_bytes = policy
                .as_ref()
                .and_then(|p| p.max_result_bytes)
                .unwrap_or(DEFAULT_RESULT_BYTES);
            let snapshot_bytes = snapshot_bytes.unwrap_or(cadre_runtime::DEFAULT_SNAPSHOT_BYTES);
            if !out.configure(result_bytes, snapshot_bytes) {
                return vec![invalid(
                    id,
                    "INVALID_POLICY",
                    "invalid result or snapshot budget",
                )];
            }
            self.scheduler = Scheduler::with_snapshot_budget(snapshot_bytes);
            if let Some(lanes) = lanes
                && let Err(message) = self.scheduler.set_lanes(lanes)
            {
                return vec![invalid(id, "INVALID_LANES", message)];
            }
            if let Some(repo) = repository {
                let Some(policy) = policy else {
                    return vec![invalid(
                        id,
                        "INVALID_POLICY",
                        "workspace requires sandbox policy",
                    )];
                };
                let Ok(workspace) = Workspace::new(repo, policy) else {
                    return vec![invalid(id, "INVALID_POLICY", "invalid workspace grant")];
                };
                self.jobs.workspace = Some(std::sync::Arc::new(workspace));
                capabilities.extend(["workspace", "sandbox", "acp"]);
            } else if let Some(policy) = policy {
                let Ok(sandbox) = Sandbox::new(policy) else {
                    return vec![invalid(
                        id,
                        "INVALID_POLICY",
                        "invalid sandbox authorization",
                    )];
                };
                self.jobs.sandbox = Some(sandbox);
                capabilities.extend(["sandbox", "acp"]);
            }
            self.hello = true;
            return vec![Reply::Ok {
                id,
                result: ResultBody::Hello {
                    protocol_version: VERSION,
                    max_frame_bytes: LIMIT,
                    stream_limits: StreamLimits {
                        capture_bytes: CAPTURE,
                        chunk_bytes: transport::CHUNK,
                        result_bytes,
                        snapshot_bytes,
                        logical_bytes: out.limit,
                        in_flight_bytes: transport::ADMISSION_BYTES,
                    },
                    capabilities,
                },
            }];
        }
        if !self.hello {
            return vec![invalid(id, "HELLO_REQUIRED", "send runtime.hello first")];
        }
        if out.congested()
            && matches!(
                call,
                Call::Start { .. }
                    | Call::Plan { .. }
                    | Call::Workspace { .. }
                    | Call::Check { .. }
                    | Call::Exec { .. }
                    | Call::Verify { .. }
                    | Call::Agent { .. }
            )
        {
            return vec![invalid(
                id,
                "BUSY",
                "drain pending results before submitting work",
            )];
        }
        let owner = match &call {
            Call::Exec { invocation, .. }
            | Call::Verify { invocation, .. }
            | Call::Agent { invocation, .. }
            | Call::Workspace { invocation, .. } => *invocation,
            Call::Check { invocation, .. } => Some(*invocation),
            _ => None,
        };
        if owner.is_some_and(|i| !self.scheduler.is_active(i) || self.jobs.draining(i)) {
            return vec![invalid(id, "STALE_INVOCATION", "invocation is not active")];
        }
        let starting = matches!(call, Call::Start { .. });
        let responding = match &call {
            Call::Respond { invocation, .. } => Some(*invocation),
            _ => None,
        };
        let input = match call {
            Call::Plan { tasks } => {
                return vec![match self.scheduler.plan(tasks) {
                    Ok((order, tails)) => Reply::Ok {
                        id,
                        result: ResultBody::Planned {
                            plan: GraphPlan { order, tails },
                        },
                    },
                    Err(message) => invalid(id, "INVALID_GRAPH", message),
                }];
            }
            Call::Stop { request_id } => {
                if request_id == 0 || request_id >= id {
                    return vec![invalid(id, "REQUEST_ID", "unknown stop target")];
                }
                self.jobs
                    .cancel(&mut self.scheduler.admission, Some(request_id), None);
                return vec![Reply::Ok {
                    id,
                    result: ResultBody::Accepted {},
                }];
            }
            Call::Workspace {
                operation,
                lease_id,
                ..
            } => {
                return self.jobs.manage(id, operation, owner, lease_id);
            }
            Call::Verify { .. } | Call::Exec { .. } | Call::Agent { .. } | Call::Check { .. } => {
                let (work, lease) = match call {
                    Call::Verify { lease_id, .. } => (Work::Verify, lease_id),
                    Call::Check {
                        commands,
                        policies,
                        advisory,
                        lease_id,
                        ..
                    } => (
                        Work::Check(jobs::Checks {
                            commands,
                            policies,
                            advisory,
                        }),
                        lease_id,
                    ),
                    Call::Exec {
                        launch, lease_id, ..
                    } => (Work::Exec(launch), lease_id),
                    Call::Agent {
                        launch,
                        agent,
                        lease_id,
                        ..
                    } => (Work::Agent(launch, agent), lease_id),
                    _ => unreachable!(),
                };
                return self.jobs.start(
                    &mut self.scheduler.admission,
                    now,
                    id,
                    owner,
                    work,
                    lease.as_deref(),
                );
            }
            Call::Start {
                priority,
                tasks,
                loops,
                durable,
            } => Input::Start {
                priority,
                tasks,
                loops,
                durable,
            },
            Call::Respond { invocation, .. } | Call::Flush { invocation, .. }
                if self.jobs.draining(invocation) =>
            {
                return vec![invalid(id, "STALE_INVOCATION", "callback already returned")];
            }
            Call::Flush {
                handle_id,
                invocation,
                changes,
            } => Input::Flush {
                run: handle_id,
                invocation,
                changes,
            },
            Call::Saved {
                handle_id,
                revision,
                committed,
            } => Input::Saved {
                run: handle_id,
                revision,
                committed,
            },
            Call::Cancel { handle_id } => Input::Cancel(handle_id),
            Call::Pause { handle_id } => Input::Pause(handle_id),
            Call::Resume { handle_id } => Input::Resume(handle_id),
            Call::Built {
                handle_id,
                expansion,
                tasks,
                error,
            } => Input::Built {
                run: handle_id,
                expansion,
                tasks,
                error,
            },
            Call::Respond {
                handle_id,
                invocation,
                agent_failure,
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
                    return vec![Reply::Ok {
                        id,
                        result: ResultBody::Accepted {},
                    }];
                }
                let verification = self.jobs.verification(invocation);
                let check_error = verification.as_ref().and_then(|v| v.error_code);
                let failure = self.jobs.agent_failure(invocation);
                if let Some((code, retry_after_ms)) =
                    failure.filter(|_| check_error.is_none() && agent_failure && error.is_some())
                {
                    Input::AgentFailed {
                        run: handle_id,
                        invocation,
                        code: code.into(),
                        retry_after_ms,
                    }
                } else {
                    Input::Respond {
                        run: handle_id,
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
            Call::Close {} => {
                self.closed = true;
                return vec![Reply::Ok {
                    id,
                    result: ResultBody::Accepted {},
                }];
            }
            Call::Hello { .. } => unreachable!(),
        };
        match self.scheduler.advance(now, input) {
            Ok(t) => {
                if let Some(invocation) = responding {
                    self.jobs.retire(invocation);
                }
                let result = if starting {
                    ResultBody::Started { handle_id: t.run }
                } else {
                    ResultBody::Accepted {}
                };
                let mut frames = vec![Reply::Ok { id, result }];
                self.events(&mut frames, t.actions);
                frames
            }
            Err(message) => vec![Reply::Err {
                id,
                error: Problem {
                    domain: "graph",
                    code: "REJECTED",
                    message,
                },
            }],
        }
    }

    fn settled(&mut self, now: u64, frames: &mut Vec<Reply>) -> io::Result<()> {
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
            self.events(frames, transition.actions);
        }
        Ok(())
    }

    fn events(&mut self, frames: &mut Vec<Reply>, actions: Vec<(u32, Action)>) {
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
            let seq = self.sequences.entry(handle_id).or_default();
            *seq += 1;
            let seq = *seq;
            if matches!(event, Action::Finish { .. }) {
                self.sequences.remove(&handle_id);
            }
            frames.push(Reply::Event {
                handle_id,
                seq,
                event,
            });
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn run() -> io::Result<()> {
    let mut out = Outbox::new()?;
    let mut input = RequestBuffer::default();
    let mut session = Session::default();
    let (sender, mut lines) = tokio::sync::mpsc::channel(16);
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let mut line = Vec::new();
            let read = stdin
                .by_ref()
                .take(LIMIT as u64)
                .read_until(b'\n', &mut line);
            if matches!(read, Ok(0)) {
                break;
            }
            let last = !line.ends_with(b"\n") || read.is_err();
            if sender.blocking_send(read.map(|_| line)).is_err() || last {
                break;
            }
        }
    });
    let clock = Instant::now();
    let mut failure = None;
    let mut closing = loop {
        let can_read = out.can_read();
        let wake = session.scheduler.wake_at();
        let line = tokio::select! {
            () = async { tokio::time::sleep_until((clock + Duration::from_millis(wake.unwrap())).into()).await }, if wake.is_some() => {
                let step = session.scheduler.advance(clock.elapsed().as_millis() as u64, Input::Tick).map_err(io::Error::other)?;
                let mut frames = vec![];
                session.events(&mut frames, step.actions);
                out.enqueue(frames)?;
                continue;
            }
            progress = out.progress(), if out.pending() => {
                if let Err(error) = progress {
                    failure = Some(error);
                    break vec![];
                }
                continue;
            }
            replies = session.jobs.next(&mut session.scheduler.admission, clock), if session.jobs.active() => {
                let (handle,reply) = replies?;
                out.push(handle,reply)?;
                let mut frames = Vec::new();
                session.settled(clock.elapsed().as_millis() as u64, &mut frames)?;
                out.enqueue(frames)?;
                continue;
            }
            line = lines.recv(), if can_read => line.transpose()?,
        };
        let Some(line) = line else {
            if input.incomplete() {
                failure = Some(io::Error::other("incomplete request transfer"));
            }
            break Vec::new();
        };
        let replies = if !line.ends_with(b"\n") {
            session.closed = true;
            vec![invalid(
                0,
                "FRAME_LIMIT",
                "expected a newline within 65536 bytes",
            )]
        } else {
            let (transfer, line) = match input.accept(line, out.limit) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(error) => {
                    failure = Some(error);
                    break vec![];
                }
            };
            match serde_json::from_slice(&line) {
                Ok(Request::Request { id, .. }) if transfer.is_some_and(|t| t != id) => {
                    failure = Some(io::Error::other("request transfer ID mismatch"));
                    break vec![];
                }
                Ok(Request::Request { id, call }) => {
                    session.request(clock.elapsed().as_millis() as u64, id, call, &mut out)
                }
                Err(_) => {
                    let id = serde_json::from_slice::<serde_json::Value>(&line)
                        .ok()
                        .and_then(|v| u32::try_from(v["id"].as_u64()?).ok())
                        .unwrap_or(0);
                    vec![invalid(id, "INVALID_REQUEST", "invalid protocol request")]
                }
            }
        };
        if session.closed {
            break replies;
        }
        out.enqueue(replies)?;
    };
    session
        .jobs
        .cancel(&mut session.scheduler.admission, None, None);
    while session.jobs.active() {
        let (handle, reply) = session
            .jobs
            .next(&mut session.scheduler.admission, clock)
            .await?;
        if session.closed {
            out.push(handle, reply)?;
        }
    }
    if let Some(manager) = session.jobs.workspace.take() {
        manager.close().await?;
    }
    if session.closed {
        let actions = std::mem::take(&mut session.scheduler).shutdown();
        session.events(&mut closing, actions);
        out.enqueue(closing)?;
    }
    if let Some(error) = failure {
        return Err(error);
    }
    while out.pending() {
        out.progress().await?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => run(),
        Some("schema") => {
            let schema = SchemaSettings::draft07()
                .into_generator()
                .into_root_schema_for::<Frame>();
            println!("{}", serde_json::to_string_pretty(&schema)?);
            Ok(())
        }
        Some("--version") => {
            println!("cadre-runtime {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err(io::Error::other(
            "usage: cadre-runtime serve|schema|--version",
        )),
    }
}
