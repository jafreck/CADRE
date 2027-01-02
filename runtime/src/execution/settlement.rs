//! Bounded capture, pipe teardown and execution reports for all process roles.
use super::pipeline::Process;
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
    pub(super) diagnostic: Option<String>,
}

// Never forward arbitrary I/O error text, which can include private host paths.
fn diagnostic(operation: &str, error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("{operation}: {:?} (OS error {code})", error.kind()),
        None => format!("{operation}: {:?}", error.kind()),
    }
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
            diagnostic: exit
                .as_ref()
                .err()
                .map(|e| diagnostic("teardown", e))
                .or_else(|| stdout.as_ref().err().map(|e| diagnostic("stdout drain", e)))
                .or_else(|| stderr.as_ref().err().map(|e| diagnostic("stderr drain", e))),
            exit_code: exit.ok().flatten(),
            stdout: stdout.unwrap_or_default(),
            stderr: stderr.unwrap_or_default(),
        }
    }
}

impl Settlement {
    pub(super) async fn finish_recording(&mut self, writer: transcript::Recorder) -> bool {
        if self.diagnostic.is_some() {
            return false;
        }
        if let Err(error) = writer.finish(self.stdout.saved && self.stderr.saved).await {
            self.diagnostic = Some(diagnostic("recording", &error));
            return false;
        }
        true
    }

    pub(super) fn execution(
        self,
        effective: Effective,
        mut status: Status,
        agent: Option<AgentOutcome>,
        log: Option<CommandLog>,
    ) -> Execution {
        if status == Status::Completed && self.diagnostic.is_some() {
            status = Status::Failed;
        }
        Execution {
            stdout: self.stdout.bytes,
            stderr: self.stderr.bytes,
            report: Report {
                exit_code: self.exit_code,
                stdout_truncated: self.stdout.truncated,
                stderr_truncated: self.stderr.truncated,
                log,
                diagnostic: self.diagnostic,
                ..Report::new(effective, status, agent)
            },
        }
    }
}

#[test]
fn diagnostic_omits_private_error_text() {
    assert_eq!(
        diagnostic("teardown", &io::Error::other("private host details")),
        "teardown: Other"
    );
}
