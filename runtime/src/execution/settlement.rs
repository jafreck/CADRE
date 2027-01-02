//! Bounded capture, pipe teardown and execution reports for all process roles.
use super::pipeline::Process;
use super::{
    AgentOutcome, CAPTURE, CommandLog, DRAIN, Effective, Execution, Report, SettlementError,
    Status, transcript,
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
    errors: Vec<SettlementError>,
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
        // The outer timeout drops the backend future. Keep its last stage here.
        let mut stage = "terminate";
        let exit = self.reap(&mut stage).await;
        let (stdout, stderr) = tokio::join!(finish_pipe(stdout), finish_pipe(stderr));
        Settlement::from_results(stage, exit, stdout, stderr)
    }
}

impl Settlement {
    fn from_results(
        stage: &'static str,
        exit: io::Result<Option<i32>>,
        stdout: io::Result<Capture>,
        stderr: io::Result<Capture>,
    ) -> Self {
        let mut errors = Vec::new();
        if let Err(error) = &exit {
            errors.push(SettlementError::new(stage, error));
        }
        for (stream, result) in [("drainStdout", &stdout), ("drainStderr", &stderr)] {
            if let Err(error) = result {
                errors.push(SettlementError::new(stream, error));
            }
        }
        Settlement {
            cleanup_error: !errors.is_empty(),
            errors,
            exit_code: exit.ok().flatten(),
            stdout: stdout.unwrap_or_default(),
            stderr: stderr.unwrap_or_default(),
        }
    }

    pub(super) async fn finish_recording(&mut self, writer: transcript::Recorder) -> bool {
        if self.cleanup_error {
            return false;
        }
        if let Err(error) = writer.finish(self.stdout.saved && self.stderr.saved).await {
            self.errors.push(error);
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
        if status == Status::Completed
            && (self.cleanup_error || log.as_ref().is_some_and(|log| !log.complete))
        {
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
                settlement_errors: self.errors,
                ..Report::new(effective, status, agent)
            },
        }
    }
}

#[test]
fn teardown_timeout_preserves_pipe_errors_without_leaking_messages() {
    let settled = Settlement::from_results(
        "waitProcessGroup",
        Err(io::ErrorKind::TimedOut.into()),
        Err(io::Error::from_raw_os_error(5)),
        Err(io::Error::other("private host details")),
    );
    assert!(settled.cleanup_error);
    assert_eq!(
        serde_json::to_value(&settled.errors).unwrap(),
        serde_json::json!([
            {"stage":"waitProcessGroup", "kind":"TimedOut"},
            {"stage":"drainStdout", "kind":format!("{:?}", io::Error::from_raw_os_error(5).kind()), "osCode":5},
            {"stage":"drainStderr", "kind":"Other"},
        ])
    );
}
