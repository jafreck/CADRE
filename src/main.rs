use cadre_runtime::{Action, Completion, Durable, Input, Scheduler, Task, Values};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
    Hello { protocol_version: u32 },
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
        capabilities: [&'static str; 2],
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
}

impl Session {
    fn request(&mut self, now: u64, id: u32, call: Call) -> Vec<Reply> {
        if id <= self.last_id {
            return vec![invalid(
                id,
                "REQUEST_ID",
                "expected increasing positive request IDs",
            )];
        }
        self.last_id = id;
        if let Call::Hello { protocol_version } = call {
            if self.hello || protocol_version != VERSION {
                return vec![invalid(
                    id,
                    "VERSION_MISMATCH",
                    "expected a single protocol v1 hello",
                )];
            }
            self.hello = true;
            return vec![Reply::Ok {
                id,
                result: ResultBody::Hello {
                    protocol_version: VERSION,
                    max_frame_bytes: LIMIT,
                    capabilities: ["tasks", "checkpoints"],
                },
            }];
        }
        if !self.hello {
            return vec![invalid(id, "HELLO_REQUIRED", "send runtime.hello first")];
        }
        let starting = matches!(call, Call::Start { .. });
        let input = match call {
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

fn serve(tx: mpsc::SyncSender<Vec<u8>>) -> io::Result<()> {
    let mut session = Session::default();
    let mut stdin = io::stdin().lock();
    let clock = Instant::now();
    let mut line = Vec::new();
    loop {
        line.clear();
        if stdin
            .by_ref()
            .take(LIMIT as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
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
                    session.request(clock.elapsed().as_millis() as u64, id, call)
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
        for reply in replies {
            let mut bytes = serde_json::to_vec(&reply)?;
            bytes.push(b'\n');
            if bytes.len() > LIMIT {
                return Err(io::Error::other("outgoing frame too large"));
            }
            tx.try_send(bytes)
                .map_err(|_| io::Error::other("output queue unavailable"))?;
        }
        if session.closed {
            return Ok(());
        }
    }
}

fn run() -> io::Result<()> {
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
    serve(tx)?;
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
