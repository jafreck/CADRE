//! Bounded capture, pipe teardown and execution reports for all process roles.
use super::linux::Process;
use super::{
    AgentOutcome, CAPTURE, CommandLog, DRAIN, Effective, Execution, Report, Status, transcript,
};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;
use tokio::time::timeout;

#[derive(Default)]
pub(super) struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
    saved: bool,
}

#[derive(Default)]
pub(super) struct Settlement {
    exit_code: Option<i32>,
    stdout: Capture,
    stderr: Capture,
    pub(super) cleanup_error: bool,
}

pub(crate) async fn capture(stream: impl AsyncRead + Unpin) -> io::Result<(Vec<u8>, bool)> {
    let output = drain(stream, None, 2, CAPTURE).await?;
    Ok((output.bytes, output.truncated))
}

pub(super) async fn drain(
    mut stream: impl AsyncRead + Unpin,
    sink: Option<transcript::Sink>,
    channel: u8,
    limit: usize,
) -> io::Result<Capture> {
    let mut output = Capture {
        saved: true,
        ..Default::default()
    };
    let mut buffer = [0; 8192];
    loop {
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            return Ok(output);
        }
        if limit > 0 {
            let keep = n.min(limit - output.bytes.len());
            output.bytes.extend_from_slice(&buffer[..keep]);
            output.truncated |= keep != n;
        }
        if let Some(writer) = &sink
            && output.saved
        {
            match writer.reserve().await {
                Ok(permit) => permit.record(channel, &buffer[..n]),
                Err(_) => output.saved = false,
            }
        }
    }
}

async fn finish_pipe(mut task: JoinHandle<io::Result<Capture>>) -> io::Result<Capture> {
    match timeout(DRAIN, &mut task).await {
        Ok(result) => result?,
        Err(error) => {
            // Dropping a JoinHandle alone detaches a reader with a live log sink.
            task.abort();
            let _ = task.await;
            Err(error.into())
        }
    }
}

impl Process {
    pub(super) async fn settle(
        self,
        stdout: JoinHandle<io::Result<Capture>>,
        stderr: JoinHandle<io::Result<Capture>>,
    ) -> Settlement {
        let exit = self.reap().await;
        let (stdout, stderr) = tokio::join!(finish_pipe(stdout), finish_pipe(stderr));
        Settlement {
            cleanup_error: exit.is_err() || stdout.is_err() || stderr.is_err(),
            exit_code: exit.ok().flatten(),
            stdout: stdout.unwrap_or_default(),
            stderr: stderr.unwrap_or_default(),
        }
    }
}

impl Settlement {
    pub(super) fn recorded(&self) -> bool {
        !self.cleanup_error && self.stdout.saved && self.stderr.saved
    }

    pub(super) fn execution(
        self,
        effective: Effective,
        mut status: Status,
        agent: Option<AgentOutcome>,
        log: Option<CommandLog>,
    ) -> Execution {
        if status == Status::Completed
            && (self.cleanup_error
                || log.as_ref().is_some_and(|log| !log.complete)
                || agent
                    .as_ref()
                    .is_some_and(|agent| agent.error_code.is_some()))
        {
            status = Status::Failed;
        }
        Execution {
            stdout: self.stdout.bytes,
            stderr: self.stderr.bytes,
            report: Report {
                effective,
                status,
                agent,
                exit_code: self.exit_code,
                proof: None,
                stdout_truncated: self.stdout.truncated,
                stderr_truncated: self.stderr.truncated,
                log,
                service_error: None,
            },
        }
    }
}

impl Execution {
    pub fn unlaunched(effective: Effective, status: Status, agent: Option<AgentOutcome>) -> Self {
        Settlement::default().execution(effective, status, agent, None)
    }
}
