mod jobs;
use cadre_runtime::Verification;
use cadre_runtime::execution::{Agent, Launch, Policy, Report, Sandbox};
use cadre_runtime::workspace::{Info, Operation, Workspace};
use cadre_runtime::{Action, Completion, Durable, Input, Scheduler, Task, Values};
use jobs::{Data, Jobs, Work};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const LIMIT: usize = 64 * 1024;
const VERSION: u32 = 1;
type Writer = mpsc::SyncSender<Vec<u8>>;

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
        policy: Option<Policy>,
        repository: Option<std::path::PathBuf>,
    },
    #[serde(rename = "workspace.apply")]
    Workspace {
        operation: Operation,
        invocation: Option<u32>,
    },
    #[serde(rename = "sandbox.check")]
    Check {
        commands: Box<[Launch; 2]>,
        invocation: u32,
    },
    #[serde(rename = "runtime.stop")]
    Stop { request_id: u32 },
    #[serde(rename = "sandbox.verify")]
    Verify {},
    #[serde(rename = "sandbox.exec")]
    Exec {
        launch: Launch,
        invocation: Option<u32>,
    },
    #[serde(rename = "agent.run")]
    Agent {
        launch: Launch,
        agent: Agent,
        #[serde(default)]
        stream: bool,
        invocation: Option<u32>,
    },
    #[serde(rename = "runtime.close")]
    Close {},
    #[serde(rename = "runtime.cancel")]
    Cancel { handle_id: u32 },
    #[serde(rename = "graph.start")]
    Start {
        priority: i32,
        tasks: Vec<Task>,
        durable: Option<Box<Durable>>,
    },
    #[serde(rename = "graph.respond")]
    Respond {
        handle_id: u32,
        invocation: u32,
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
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
enum ResultBody {
    Hello {
        protocol_version: u32,
        max_frame_bytes: usize,
        capabilities: Vec<&'static str>,
    },
    Executed {
        execution: Box<Report>,
        invocation: Option<u32>,
    },
    Checked {
        verification: Verification,
    },
    Workspace {
        workspace: Info,
    },
    Started {
        handle_id: u32,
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
    Stream {
        id: u32,
        seq: u32,
        data: Data,
    },
}

#[derive(JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
enum Frame {
    Request(Request),
    Reply(Reply),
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
    sandbox: Option<Arc<Sandbox>>,
    jobs: Jobs,
}

impl Session {
    fn request(&mut self, now: u64, id: u32, call: Call, tx: &Writer) -> Vec<Reply> {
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
            let mut capabilities = vec!["tasks", "checkpoints"];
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
                self.jobs.workspace = Some(workspace);
                capabilities.extend(["workspace", "sandbox", "acp"]);
            } else if let Some(policy) = policy {
                let Ok(sandbox) = Sandbox::new(policy) else {
                    return vec![invalid(
                        id,
                        "INVALID_POLICY",
                        "invalid sandbox authorization",
                    )];
                };
                self.sandbox = Some(sandbox);
                capabilities.extend(["sandbox", "acp"]);
            }
            self.hello = true;
            return vec![Reply::Ok {
                id,
                result: ResultBody::Hello {
                    protocol_version: VERSION,
                    max_frame_bytes: LIMIT,
                    capabilities,
                },
            }];
        }
        if !self.hello {
            return vec![invalid(id, "HELLO_REQUIRED", "send runtime.hello first")];
        }
        let starting = matches!(call, Call::Start { .. });
        let input = match call {
            Call::Stop { request_id } => {
                if request_id == 0 || request_id >= id {
                    return vec![invalid(id, "REQUEST_ID", "unknown stop target")];
                }
                self.jobs.cancel(Some(request_id), None);
                return vec![Reply::Ok {
                    id,
                    result: ResultBody::Accepted {},
                }];
            }
            Call::Workspace {
                operation,
                invocation,
            } => {
                if invocation.is_some_and(|i| !self.scheduler.is_active(i)) {
                    return vec![invalid(id, "STALE_INVOCATION", "invocation is not active")];
                }
                return self.jobs.manage(id, operation, invocation);
            }
            Call::Verify {} | Call::Exec { .. } | Call::Agent { .. } | Call::Check { .. } => {
                let Some(sandbox) = self
                    .sandbox
                    .clone()
                    .or_else(|| self.jobs.workspace.as_ref().and_then(Workspace::sandbox))
                else {
                    return vec![invalid(
                        id,
                        "NOT_AUTHORIZED",
                        "session has no sandbox grant",
                    )];
                };
                let (work, invocation) = match call {
                    Call::Verify {} => (Work::Verify, None),
                    Call::Check {
                        commands,
                        invocation,
                    } => (Work::Check(commands), Some(invocation)),
                    Call::Exec { launch, invocation } => (Work::Exec(launch), invocation),
                    Call::Agent {
                        launch,
                        agent,
                        stream,
                        invocation,
                    } => (Work::Agent(launch, agent, stream), invocation),
                    _ => unreachable!(),
                };
                if invocation.is_some_and(|i| !self.scheduler.is_active(i)) {
                    return vec![invalid(id, "STALE_INVOCATION", "invocation is not active")];
                }
                return self
                    .jobs
                    .start(now, id, invocation, work, sandbox, tx.clone());
            }
            Call::Start {
                priority,
                tasks,
                durable,
            } => Input::Start {
                priority,
                tasks,
                durable,
            },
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
            Call::Respond {
                handle_id,
                invocation,
                error,
                output,
            } => {
                if self.jobs.owns(invocation) {
                    return vec![invalid(id, "BUSY", "invocation has unsettled processes")];
                }
                if error.as_ref().is_some_and(|s| s.len() > 4096) {
                    return vec![invalid(
                        id,
                        "ERROR_LIMIT",
                        "callback errors must fit 4096 bytes",
                    )];
                }
                Input::Respond {
                    run: handle_id,
                    invocation,
                    error,
                    output,
                }
            }
            Call::Close {} => {
                self.closed = true;
                let actions = std::mem::take(&mut self.scheduler).shutdown();
                return self.replies(id, ResultBody::Accepted {}, actions);
            }
            Call::Hello { .. } => unreachable!(),
        };
        match self.scheduler.advance(now, input) {
            Ok(t) => {
                let result = if starting {
                    ResultBody::Started { handle_id: t.run }
                } else {
                    ResultBody::Accepted {}
                };
                self.replies(id, result, t.actions)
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

    fn replies(&mut self, id: u32, result: ResultBody, actions: Vec<(u32, Action)>) -> Vec<Reply> {
        let mut frames = vec![Reply::Ok { id, result }];
        for (handle_id, event) in actions {
            if let Action::Cancel { invocation } = &event {
                self.jobs.cancel(None, Some(*invocation));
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
        frames
    }
}

fn write(tx: &Writer, reply: Reply) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    if bytes.len() > LIMIT {
        return Err(io::Error::other("outgoing frame too large"));
    }
    tx.try_send(bytes)
        .map_err(|_| io::Error::other("output queue unavailable"))
}

async fn serve(tx: Writer) -> io::Result<()> {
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
    loop {
        let line = tokio::select! {
            replies=session.jobs.next(clock), if session.jobs.active()=>{
                for reply in replies? { write(&tx,reply)?; }
                continue;
            }
            line=lines.recv()=>line.transpose()?,
        };
        let Some(line) = line else {
            session.jobs.cancel(None, None);
            while session.jobs.active() {
                session.jobs.next(clock).await?;
            }
            return Ok(());
        };
        let replies = if !line.ends_with(b"\n") {
            session.closed = true;
            vec![invalid(
                0,
                "FRAME_LIMIT",
                "expected a newline within 65536 bytes",
            )]
        } else {
            match serde_json::from_slice(&line) {
                Ok(Request::Request { id, call }) => {
                    session.request(clock.elapsed().as_millis() as u64, id, call, &tx)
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
            session.jobs.cancel(None, None);
            while session.jobs.active() {
                for reply in session.jobs.next(clock).await? {
                    write(&tx, reply)?;
                }
            }
        }
        for reply in replies {
            write(&tx, reply)?;
        }
        if session.closed {
            return Ok(());
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn run() -> io::Result<()> {
    // At most 256 frames (16 MiB). Never block the input loop on stdout.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
    let (progress, watchdog) = mpsc::sync_channel(2);
    std::thread::spawn(move || {
        while watchdog.recv().is_ok() {
            if watchdog.recv_timeout(Duration::from_secs(5)).is_err() {
                eprintln!("stdout stalled");
                std::process::exit(1);
            }
        }
    });
    let writer = std::thread::spawn(move || {
        let mut out = io::stdout().lock();
        for frame in rx {
            progress.send(()).unwrap();
            if out.write_all(&frame).and_then(|_| out.flush()).is_err() {
                std::process::exit(1);
            }
            progress.send(()).unwrap();
        }
    });
    serve(tx).await?;
    writer.join().map_err(|_| io::Error::other("writer failed"))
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
