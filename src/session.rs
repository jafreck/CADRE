//! Session orchestration shared by the runtime and its protocol driver.
mod jobs;
mod transport;
use crate::execution::{Agent, CAPTURE, DEFAULT_RESULT_BYTES, Launch, Policy, Report, Sandbox};
use crate::workspace::{Info, Operation, Workspace};
use crate::{Action, Completion, Input, Scheduler, Task, Verification, VerificationLoop};
use jobs::{Jobs, Work};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read};
use std::time::{Duration, Instant};
use transport::{Chunk, Outbox, RequestBuffer};

const LIMIT: usize = 64 * 1024;
const VERSION: u32 = 4;
const ADMISSION_PENDING: usize = 64;
const MAX_PENDING: usize = 512;
const ADMISSION_METHODS: &[&str] = &[
    "graph.start",
    "graph.plan",
    "workspace.apply",
    "sandbox.check",
    "sandbox.exec",
    "sandbox.verify",
    "agent.run",
];
const REPLY_METHODS: &[&str] = &["graph.respond", "graph.built", "graph.acknowledge"];

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Request {
    Request {
        id: u32,
        #[serde(flatten)]
        call: Call,
    },
}

// Keep duplicate-key checks at the wire boundary, but decode generated tasks
// only after routing the reply so a bad child fails its builder, not the session.
#[derive(Deserialize)]
#[serde(transparent)]
struct GeneratedTask(#[serde(deserialize_with = "crate::schema::read_value")] serde_json::Value);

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
        #[serde(default)]
        child_scope: u32,
        #[serde(default)]
        decision: Option<crate::Decision>,
        #[schemars(with = "Vec<Task>")]
        tasks: Vec<GeneratedTask>,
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

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct StreamLimits {
    capture_bytes: usize,
    chunk_bytes: usize,
    result_bytes: usize,
    logical_bytes: usize,
    in_flight_bytes: usize,
    admission_methods: &'static [&'static str],
    reply_methods: &'static [&'static str],
    max_grants: u32,
    admission_pending: usize,
    max_pending: usize,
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
    Request(Box<Request>),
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
            policy,
            repository,
        } = call
        {
            if self.hello || protocol_version != VERSION {
                return vec![invalid(
                    id,
                    "VERSION_MISMATCH",
                    "expected a single protocol v4 hello",
                )];
            }
            if (policy.is_some() || repository.is_some())
                && !crate::execution::CONFINEMENT_SUPPORTED
            {
                return vec![invalid(
                    id,
                    "UNSUPPORTED_PLATFORM",
                    "confinement and Git workspaces are unavailable on this platform; omit policy and repository for host callbacks",
                )];
            }
            let mut capabilities = vec![
                "tasks",
                "attemptHooks",
                "attemptSettled",
                "lanes",
                "expansion",
                "controlFlow",
            ];
            let result_bytes = policy
                .as_ref()
                .and_then(|p| p.max_result_bytes)
                .unwrap_or(DEFAULT_RESULT_BYTES);
            if !out.configure(result_bytes) {
                return vec![invalid(id, "INVALID_POLICY", "invalid result budget")];
            }
            self.scheduler = Scheduler::default();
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
                        logical_bytes: out.limit,
                        in_flight_bytes: transport::ADMISSION_BYTES,
                        admission_methods: ADMISSION_METHODS,
                        reply_methods: REPLY_METHODS,
                        max_grants: crate::MAX_GRANTS,
                        admission_pending: ADMISSION_PENDING,
                        max_pending: MAX_PENDING,
                    },
                    capabilities,
                },
            }];
        }
        if !self.hello {
            return vec![invalid(id, "HELLO_REQUIRED", "send runtime.hello first")];
        }
        // Release is cleanup, not new work. It remains available to a lease
        // holder after its callback is cancelled and while admission is paused.
        if let Call::Workspace {
            operation: Operation::Release {},
            lease_id,
            ..
        } = call
        {
            return self.jobs.manage(id, Operation::Release {}, None, lease_id);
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
            Call::Verify { lease_id, .. } => return start_job(Work::Verify, lease_id),
            Call::Check {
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
            Call::Exec {
                launch, lease_id, ..
            } => return start_job(Work::Exec(launch), lease_id),
            Call::Agent {
                launch,
                agent,
                lease_id,
                ..
            } => return start_job(Work::Agent(launch, agent), lease_id),
            Call::Start {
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
            Call::Respond { invocation, .. } if self.jobs.draining(invocation) => {
                return vec![invalid(id, "STALE_INVOCATION", "callback already returned")];
            }
            Call::Acknowledge {
                handle_id,
                invocation,
                success,
            } => Input::Acknowledged {
                run: handle_id,
                invocation,
                success,
            },
            Call::Cancel { handle_id } => Input::Cancel(handle_id),
            Call::Pause { handle_id } => Input::Pause(handle_id),
            Call::Resume { handle_id } => Input::Resume(handle_id),
            Call::Built {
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
                let children = tasks
                    .into_iter()
                    .map(|task| serde_json::from_value(task.0))
                    .collect::<Result<_, _>>();
                let (tasks, error) = match children {
                    Ok(tasks) => (tasks, error),
                    Err(_) => (vec![], Some("invalid generated task".into())),
                };
                Input::Built {
                    run: handle_id,
                    expansion,
                    decision,
                    tasks,
                    error,
                }
            }
            Call::Respond {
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
                    return vec![Reply::Ok {
                        id,
                        result: ResultBody::Accepted {},
                    }];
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

/// Run one session over the process's stdin and stdout.
pub async fn serve() -> io::Result<()> {
    let mut out = Outbox::new()?;
    let mut session = Session::default();
    let clock = Instant::now();
    let result = drive(&mut session, &mut out, clock).await;
    // Every exit path, including transport errors, drains registered jobs
    // before releasing workspace leases.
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
    let mut closing = result?;
    if session.closed {
        let actions = std::mem::take(&mut session.scheduler).shutdown();
        session.events(&mut closing, actions);
        out.enqueue(closing)?;
    }
    while out.pending() {
        out.progress().await?;
    }
    Ok(())
}

async fn drive(session: &mut Session, out: &mut Outbox, clock: Instant) -> io::Result<Vec<Reply>> {
    let mut input = RequestBuffer::default();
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
    loop {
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
                progress?;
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
                return Err(io::Error::other("incomplete request transfer"));
            }
            return Ok(Vec::new());
        };
        let replies = if !line.ends_with(b"\n") {
            session.closed = true;
            vec![invalid(
                0,
                "FRAME_LIMIT",
                "expected a newline within 65536 bytes",
            )]
        } else {
            let Some((transfer, line)) = input.accept(line, out.limit)? else {
                continue;
            };
            match serde_json::from_slice(&line) {
                Ok(Request::Request { id, .. }) if transfer.is_some_and(|t| t != id) => {
                    return Err(io::Error::other("request transfer ID mismatch"));
                }
                Ok(Request::Request { id, call }) => {
                    session.request(clock.elapsed().as_millis() as u64, id, call, out)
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
            return Ok(replies);
        }
        out.enqueue(replies)?;
    }
}

pub fn schema() -> schemars::Schema {
    SchemaSettings::draft07()
        .into_generator()
        .into_root_schema_for::<Frame>()
}
