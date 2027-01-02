//! One invocation and any private, offline verification services share a deadline.
use super::pipeline::Process;
use super::settlement::drain;
use super::socket::Socket;
use super::{Effective, Launch, Sandbox, Status};
use super::{Role, Startup};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};

const START_FAILED: &str = "SERVICE_START_FAILED";
const EXITED: &str = "SERVICE_EXITED";

pub(super) struct Group {
    pub(super) sockets: Vec<Arc<Socket>>,
    deadline: Instant,
    cancel: Option<oneshot::Receiver<()>>,
    stops: Vec<oneshot::Sender<()>>,
    supervisors: JoinSet<bool>,
    error: Option<&'static str>,
}

impl Group {
    pub(super) fn new(effective: &Effective, cancel: Option<oneshot::Receiver<()>>) -> Self {
        Self {
            sockets: vec![],
            deadline: Instant::now() + Duration::from_millis(effective.timeout_ms.into()),
            cancel,
            stops: vec![],
            supervisors: JoinSet::new(),
            error: None,
        }
    }

    pub(super) fn pending(&mut self) -> Option<Status> {
        if self.cancel.as_mut().is_some_and(|signal| {
            !matches!(signal.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        }) {
            Some(Status::Cancelled)
        } else if Instant::now() >= self.deadline {
            Some(Status::TimedOut)
        } else if self.supervisors.try_join_next().is_some() {
            self.error = Some(EXITED);
            Some(Status::Failed)
        } else {
            None
        }
    }

    pub(super) async fn interrupted(&mut self) -> Status {
        tokio::select! {
            biased;
            _ = async { self.cancel.as_mut().unwrap().await }, if self.cancel.is_some() => Status::Cancelled,
            () = sleep_until(self.deadline) => Status::TimedOut,
            _ = self.supervisors.join_next(), if !self.supervisors.is_empty() => {
                self.error = Some(EXITED);
                Status::Failed
            }
        }
    }

    pub(super) async fn start(
        &mut self,
        sandbox: &Sandbox,
        check: &Effective,
    ) -> Result<(), Status> {
        for name in &check.services {
            let interrupted = self
                .start_one(sandbox, name, &check.directory)
                .await
                .unwrap_or(Some(Status::Failed));
            if let Some(status) = interrupted {
                if status != Status::Cancelled {
                    self.error = Some(START_FAILED);
                }
                return Err(status);
            }
        }
        Ok(())
    }

    async fn start_one(
        &mut self,
        sandbox: &Sandbox,
        name: &str,
        directory: &Path,
    ) -> io::Result<Option<Status>> {
        let spec = &sandbox.policy.services[name];
        let mut launch = Launch::new(&spec.program, spec.args.clone());
        launch.directory = Some(directory.to_owned());
        launch.network = Some(false);
        launch.writable = Some(false);
        let effective = sandbox.resolve(&launch)?;
        let socket = Arc::new(Socket::new(name, sandbox)?);
        let process = match sandbox
            .spawn(launch, &effective, Role::Service(socket.clone()), self)
            .await?
        {
            Startup::Interrupted(status) => return Ok(Some(status)),
            Startup::Running(process) => process,
        };
        let pid = process.pid;
        let (stop, signal) = oneshot::channel();
        let (ready, marker) = oneshot::channel();
        self.stops.push(stop);
        self.supervisors.spawn(supervise(*process, ready, signal));
        self.sockets.push(socket);
        tokio::select! {
            biased;
            status = self.interrupted() => Ok(Some(status)),
            result = marker => {
                if result == Ok(true) && self.sockets.last().unwrap().listening(pid)? {
                    Ok(None)
                } else {
                    Ok(Some(Status::Failed))
                }
            }
        }
    }

    pub(super) fn stop(&mut self) {
        for stop in self.stops.drain(..) {
            let _ = stop.send(());
        }
    }

    pub(super) async fn finish(mut self) -> Option<&'static str> {
        self.stop();
        while let Some(result) = self.supervisors.join_next().await {
            if !matches!(result, Ok(true)) {
                self.error.get_or_insert(EXITED);
            }
        }
        for socket in self.sockets {
            if !Arc::try_unwrap(socket).is_ok_and(|socket| socket.close().is_ok()) {
                self.error.get_or_insert(EXITED);
            }
        }
        self.error
    }
}

// Only an explicit stop followed by successful tree and pipe teardown is clean.
async fn supervise(
    mut process: Process,
    ready: oneshot::Sender<bool>,
    stop: oneshot::Receiver<()>,
) -> bool {
    let mut stdout = process.child.stdout.take().unwrap();
    let stdout = tokio::spawn(async move {
        let mut marker = [0; 6];
        let valid = stdout.read_exact(&mut marker).await.is_ok() && &marker == b"READY\n";
        let _ = ready.send(valid);
        drain(stdout, None, 2, 0).await
    });
    let stderr = tokio::spawn(drain(process.child.stderr.take().unwrap(), None, 3, 0));
    let expected = tokio::select! {
        biased;
        _ = process.child.wait() => false,
        _ = stop => matches!(process.child.try_wait(), Ok(None)),
    };
    let settled = process.settle(stdout, stderr).await;
    expected && settled.diagnostic.is_none()
}
