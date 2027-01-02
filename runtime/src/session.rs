//! Typed session engine and its versioned stdin/stdout adapter.
mod engine;
mod jobs;
mod transport;
use crate::execution::{Agent, CAPTURE, DEFAULT_RESULT_BYTES, Launch, Policy, Report};
use crate::workspace::{Info, Operation};
use crate::{Action, Completion, Task, Verification, VerificationLoop};
use base64::{Engine as _, engine::general_purpose::STANDARD};
pub use engine::{Command, Engine, Event, GraphPlan, Problem, Response};
pub use jobs::PolicyCheck;
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read};
use transport::{Chunk, Outbox, RequestBuffer};

const LIMIT: usize = 64 * 1024;
const MAX_RESULT_BYTES: usize = (u32::MAX as usize - LIMIT) / 6;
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

// Keep duplicate-key checks at the wire boundary. A bad child must fail
// its builder, not the session.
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
        #[serde(default)]
        limits: crate::Limits,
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

impl From<Response> for ResultBody {
    fn from(response: Response) -> Self {
        match response {
            Response::Executed {
                execution,
                invocation,
            } => Self::Executed {
                execution: Box::new(execution.report),
                invocation,
                stdout: STANDARD.encode(execution.stdout),
                stderr: STANDARD.encode(execution.stderr),
            },
            Response::Checked {
                verification,
                invocation,
            } => Self::Checked {
                verification,
                invocation,
            },
            Response::Workspace { workspace } => Self::Workspace { workspace },
            Response::Started { handle_id } => Self::Started { handle_id },
            Response::Planned { plan } => Self::Planned { plan },
            Response::Accepted {} => Self::Accepted {},
        }
    }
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
        seq: u64,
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
        error: Problem::runtime(code, message),
    }
}

#[derive(Default)]
struct Session {
    engine: Option<Engine>,
    closed: bool,
    last_id: u32,
    sequences: BTreeMap<u32, u64>,
}

impl Session {
    fn request(&mut self, id: u32, call: Call, out: &mut Outbox) -> Vec<Reply> {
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
            limits,
            lanes,
            policy,
            repository,
        } = call
        {
            if self.engine.is_some() || protocol_version != VERSION {
                return vec![invalid(
                    id,
                    "VERSION_MISMATCH",
                    "expected a single protocol v4 hello",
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
            if let Err(error) = engine::validate_grants(policy.as_ref(), repository.is_some()) {
                return vec![Reply::Err { id, error }];
            }
            out.configure(result_bytes);
            if repository.is_some() {
                capabilities.push("workspace");
            }
            if policy.is_some() {
                capabilities.extend(["sandbox", "acp"]);
            }
            self.engine = match Engine::with_limits(lanes, policy, repository, limits) {
                Ok(engine) => Some(engine),
                Err(error) => return vec![Reply::Err { id, error }],
            };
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
                        max_grants: limits.max_callbacks,
                        admission_pending: ADMISSION_PENDING,
                        max_pending: MAX_PENDING + limits.max_callbacks as usize * 2,
                    },
                    capabilities,
                },
            }];
        }
        let Some(engine) = &mut self.engine else {
            return vec![invalid(id, "HELLO_REQUIRED", "send runtime.hello first")];
        };
        if out.congested()
            && !matches!(
                call,
                Call::Workspace {
                    operation: Operation::Release {},
                    ..
                }
            )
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
        let command = match call {
            Call::Plan { tasks } => Command::Plan { tasks },
            Call::Stop { request_id } => Command::Stop { request_id },
            Call::Workspace {
                operation,
                invocation,
                lease_id,
            } => Command::Workspace {
                operation,
                invocation,
                lease_id,
            },
            Call::Verify {
                invocation,
                lease_id,
            } => Command::Verify {
                invocation,
                lease_id,
            },
            Call::Check {
                commands,
                policies,
                advisory,
                invocation,
                lease_id,
            } => Command::Check {
                commands,
                policies,
                advisory,
                invocation,
                lease_id,
            },
            Call::Exec {
                launch,
                invocation,
                lease_id,
            } => Command::Exec {
                launch,
                invocation,
                lease_id,
            },
            Call::Agent {
                launch,
                agent,
                invocation,
                lease_id,
            } => Command::Agent {
                launch,
                agent,
                invocation,
                lease_id,
            },
            Call::Start {
                priority,
                tasks,
                loops,
                await_completion,
                observe_attempts,
            } => Command::Start {
                priority,
                tasks,
                loops,
                await_completion,
                observe_attempts,
            },
            Call::Acknowledge {
                handle_id,
                invocation,
                success,
            } => Command::Acknowledge {
                handle_id,
                invocation,
                success,
            },
            Call::Cancel { handle_id } => Command::Cancel { handle_id },
            Call::Pause { handle_id } => Command::Pause { handle_id },
            Call::Resume { handle_id } => Command::Resume { handle_id },
            Call::Built {
                handle_id,
                expansion,
                child_scope,
                decision,
                tasks,
                error,
            } => {
                let children = tasks
                    .into_iter()
                    .map(|task| serde_json::from_value(task.0))
                    .collect::<Result<_, _>>();
                let (tasks, error) = match children {
                    Ok(tasks) => (tasks, error),
                    Err(_) => (vec![], Some("invalid generated task".into())),
                };
                Command::Built {
                    handle_id,
                    expansion,
                    child_scope,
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
            } => Command::Respond {
                handle_id,
                invocation,
                agent_failure,
                approval_failed,
                error,
                output,
            },
            Call::Close {} => {
                self.closed = true;
                return vec![Reply::Ok {
                    id,
                    result: ResultBody::Accepted {},
                }];
            }
            Call::Hello { .. } => unreachable!(),
        };
        let events = engine.submit(id, command);
        events.into_iter().map(|event| self.reply(event)).collect()
    }

    fn reply(&mut self, event: Event) -> Reply {
        match event {
            Event::Reply {
                id,
                result: Ok(response),
            } => Reply::Ok {
                id,
                result: response.into(),
            },
            Event::Reply {
                id,
                result: Err(error),
            } => Reply::Err { id, error },
            Event::Action { handle_id, event } => {
                let seq = self.sequences.entry(handle_id).or_default();
                *seq += 1;
                let seq = *seq;
                if matches!(event, Action::Finish { .. }) {
                    self.sequences.remove(&handle_id);
                }
                Reply::Event {
                    handle_id,
                    seq,
                    event,
                }
            }
        }
    }
}

/// Run one session over the process's stdin and stdout.
pub async fn serve() -> io::Result<()> {
    let mut out = Outbox::new()?;
    let mut session = Session::default();
    let mut result = drive(&mut session, &mut out).await;
    // Every exit path, including transport errors, drains registered jobs
    // before releasing workspace leases. The close reply separates job
    // replies from the scheduler's terminal actions.
    if let Some(mut engine) = session.engine.take() {
        let actions = engine
            .shutdown_with(|handle, reply| {
                if session.closed
                    && result.is_ok()
                    && let Err(error) = out.push(handle, session.reply(reply))
                {
                    result = Err(error);
                }
            })
            .await?;
        if session.closed
            && let Ok(closing) = &mut result
        {
            closing.extend(actions.into_iter().map(|event| session.reply(event)));
        }
    }
    out.enqueue(result?)?;
    while out.pending() {
        out.progress().await?;
    }
    Ok(())
}

async fn drive(session: &mut Session, out: &mut Outbox) -> io::Result<Vec<Reply>> {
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
        let line = tokio::select! {
            progress = out.progress(), if out.pending() => {
                progress?;
                continue;
            }
            batch = async { session.engine.as_mut().unwrap().next_batch().await }, if session.engine.is_some() => {
                let (handle, events) = batch?;
                for event in events {
                    out.push(handle, session.reply(event))?;
                }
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
                Ok(Request::Request { id, call }) => session.request(id, call, out),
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
