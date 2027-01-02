//! One invocation and any private, offline verification services share a deadline.
use super::linux::{Process, Role, Startup};
use super::policy::{below, check_mount_aliases, private_directory, valid_name};
use super::settlement::drain;
use super::{CAPTURE, Effective, Launch, RUNTIME, Sandbox, Status, denied};
use rustix::process::Pid;
use schemars::JsonSchema;
use serde::Deserialize;
use std::fs::File;
use std::io::{self, BufRead};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};

const START_FAILED: &str = "SERVICE_START_FAILED";
const EXITED: &str = "SERVICE_EXITED";

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl Service {
    pub(super) fn validate(&self, name: &str) -> io::Result<()> {
        // Linux sockaddr_un.sun_path includes a terminating NUL.
        if !valid_name(name, b".")
            || "/services//socket".len() + name.len() >= 108
            || self.args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(denied("invalid service grant"));
        }
        Ok(())
    }
}

pub(super) struct Socket {
    directory: tempfile::TempDir,
    pin: File,
    path: String,
}

impl Socket {
    fn new(name: &str, sandbox: &Sandbox) -> io::Result<Self> {
        let policy = &sandbox.policy;
        let parent = std::env::temp_dir().canonicalize()?;
        if std::iter::once(&policy.root)
            .chain(policy.inputs.values())
            .chain(policy.toolchains.values())
            .chain(&policy.transcript_directory)
            .chain(&policy.command_directory)
            .any(|mount| parent.starts_with(mount))
            || RUNTIME.iter().any(|mount| parent.starts_with(mount))
        {
            return Err(denied("service sockets must be outside sandbox grants"));
        }
        let directory = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let pin = private_directory(directory.path())?;
        check_mount_aliases(
            [&pin, &sandbox.root]
                .into_iter()
                .chain(sandbox.inputs.values())
                .chain(sandbox.toolchains.values()),
        )?;
        Ok(Self {
            pin,
            directory,
            path: format!("/services/{name}"),
        })
    }

    pub(super) fn mount(&self, writable: bool) -> io::Result<(File, String, bool)> {
        Ok((self.pin.try_clone()?, self.path.clone(), writable))
    }

    fn listening(&self, pid: Pid) -> io::Result<bool> {
        if !below(&self.pin, Path::new("socket"))?
            .metadata()?
            .file_type()
            .is_socket()
        {
            return Ok(false);
        }
        // Observe SO_ACCEPTCON in the service's network namespace. A probe
        // connection would consume a request and could break its protocol.
        let table = File::open(format!("/proc/{}/net/unix", pid.as_raw_nonzero()))?;
        let path = format!("{}/socket", self.path);
        for line in io::BufReader::new(io::Read::take(table, CAPTURE as u64)).lines() {
            let line = line?;
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            if let [_, _, _, "00010000", _, _, _, address] = fields.as_slice()
                && *address == path
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(super) struct Group {
    pub(super) sockets: Vec<Socket>,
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
        let socket = Socket::new(name, sandbox)?;
        let process = match sandbox
            .spawn(&launch, &effective, Role::Service(&socket), self)
            .await?
        {
            Startup::Interrupted(status) => return Ok(Some(status)),
            Startup::Running(process) => process,
        };
        let pid = process.pid;
        let (stop, signal) = oneshot::channel();
        let (ready, marker) = oneshot::channel();
        self.stops.push(stop);
        self.supervisors.spawn(supervise(process, ready, signal));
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
            if socket.directory.close().is_err() {
                self.error.get_or_insert(EXITED);
            }
        }
        self.error
    }
}

// Only an explicit stop followed by successful namespace and pipe teardown is clean.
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
    expected && !settled.cleanup_error
}
