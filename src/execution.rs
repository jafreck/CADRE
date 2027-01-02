//! Linux execution boundary. Both commands and ACP use the same pinned mounts.
mod acp;
mod transcript;
pub use acp::{Agent, AgentOutcome, AgentOutput, OutputRequest, Transcript, Usage};
use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until, timeout};

pub const CAPTURE: usize = 65536;
pub const DEFAULT_RESULT_BYTES: usize = 8 * 1024 * 1024;
const DRAIN: Duration = Duration::from_secs(2);

#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub root: PathBuf,
    #[serde(rename = "transcriptDirectory")]
    pub transcript_directory: Option<PathBuf>,
    #[serde(rename = "maxResultBytes")]
    pub max_result_bytes: Option<usize>,
    #[serde(default)]
    pub writable: bool,
    #[serde(default)]
    pub network: bool,
    pub tool: Option<PathBuf>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Launch {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub directory: Option<PathBuf>,
    pub writable: Option<bool>,
    pub network: Option<bool>,
    pub timeout_ms: Option<u32>,
}

impl Launch {
    pub fn new(program: &str, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            directory: None,
            writable: None,
            network: None,
            timeout_ms: None,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Effective {
    pub directory: PathBuf,
    pub writable: bool,
    pub network: bool,
    pub timeout_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Proof {
    pub workspace_writable: bool,
    pub protected_write_denied: bool,
    pub network_denied: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub effective: Effective,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub proof: Option<Proof>,
    pub agent: Option<AgentOutcome>,
}

#[derive(Debug)]
pub struct Execution {
    pub report: Report,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub struct Sandbox {
    root: File,
    tool: Option<File>,
    logs: Option<File>,
    policy: Policy,
}

fn denied(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

fn pin(path: &Path, directory: bool) -> io::Result<File> {
    if !path.is_absolute() || path.parent().is_none() || path.canonicalize()? != path {
        return Err(denied("authorization requires a canonical non-root path"));
    }
    let file = File::from(openat2(
        rustix::fs::CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let meta = file.metadata()?;
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(denied("invalid authorized file type"));
    }
    Ok(file)
}

fn below(root: &File, path: &Path) -> Result<File, Errno> {
    openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map(File::from)
}

impl Sandbox {
    pub fn new(policy: Policy) -> io::Result<Arc<Self>> {
        if policy
            .max_result_bytes
            .is_some_and(|n| n == 0 || n > (u32::MAX as usize - 65536) / 6)
        {
            return Err(denied("invalid result budget"));
        }
        let root = pin(&policy.root, true)?;
        let tool = policy.tool.as_deref().map(|p| pin(p, false)).transpose()?;
        let logs = policy
            .transcript_directory
            .as_deref()
            .map(|path| {
                if path.starts_with(&policy.root)
                    || policy.root.starts_with(path)
                    || ["/usr/bin", "/usr/lib", "/usr/lib64"]
                        .iter()
                        .any(|p| path.starts_with(p))
                    || policy.tool.as_ref().is_some_and(|p| p.starts_with(path))
                {
                    return Err(denied("transcripts require a separate private directory"));
                }
                let dir = pin(path, true)?;
                let metadata = dir.metadata()?;
                if metadata.uid() != rustix::process::geteuid().as_raw()
                    || metadata.mode() & 0o077 != 0
                {
                    return Err(denied("transcript directory is not private"));
                }
                Ok(dir)
            })
            .transpose()?;
        if policy.environment.iter().any(|(name, value)| {
            name.is_empty()
                || name.contains(['=', '\0'])
                || value.contains('\0')
                || matches!(name.as_str(), "HOME" | "PATH" | "TMPDIR" | "PWD")
        }) {
            return Err(denied("invalid or reserved environment key"));
        }
        Ok(Arc::new(Self {
            root,
            tool,
            logs,
            policy,
        }))
    }

    pub fn resolve(&self, launch: &Launch) -> io::Result<Effective> {
        let writable = launch.writable.unwrap_or(self.policy.writable);
        let network = launch.network.unwrap_or(self.policy.network);
        let timeout_ms = launch.timeout_ms.unwrap_or(30000);
        let directory = launch.directory.clone().unwrap_or_else(|| ".".into());
        if (network && !self.policy.network)
            || (writable && !self.policy.writable)
            || !(1..=300000).contains(&timeout_ms)
            || directory.components().any(|part| match part {
                Component::CurDir => false,
                Component::Normal(name) => name == ".git",
                _ => true,
            })
        {
            return Err(denied("launch exceeds authorized policy"));
        }
        let program = Path::new(&launch.program);
        let meta = if launch.program == "/tool" {
            self.tool
                .as_ref()
                .ok_or_else(|| denied("missing tool grant"))?
                .metadata()?
        } else if program.parent() == Some(Path::new("/usr/bin")) {
            program.metadata()?
        } else {
            return Err(denied("expected /usr/bin program or authorized /tool"));
        };
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return Err(denied("not an executable file"));
        }
        Ok(Effective {
            directory,
            writable,
            network,
            timeout_ms,
        })
    }

    async fn spawn(
        &self,
        launch: &Launch,
        effective: &Effective,
        interactive: bool,
    ) -> io::Result<(Child, OwnedFd)> {
        let work = below(&self.root, &effective.directory)?;
        if !work.metadata()?.is_dir() {
            return Err(denied("expected working directory"));
        }
        let mut cmd = Command::new("/usr/bin/bwrap");
        cmd.env_clear()
            .kill_on_drop(true)
            .stdin(if interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args([
                "--die-with-parent",
                "--new-session",
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--cap-drop",
                "ALL",
            ]);
        if effective.network {
            cmd.arg("--share-net");
        }
        for path in ["/usr/bin", "/usr/lib", "/usr/lib64"] {
            cmd.args(["--ro-bind", path, path]);
        }
        // Standalone agent binaries can unpack their runtime into private scratch.
        let scratch = if launch.program == "/tool" {
            "536870912"
        } else {
            "67108864"
        };
        cmd.args([
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--size",
            scratch,
            "--tmpfs",
            "/tmp",
            "--size",
            scratch,
            "--tmpfs",
            "/home",
            "--setenv",
            "HOME",
            "/home",
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
        ]);
        let mut mounts = vec![(work, "/work", effective.writable)];
        if effective.writable {
            match below(&mounts[0].0, Path::new(".git")) {
                Ok(git) => mounts.push((git, "/work/.git", false)),
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut environment = None;
        if launch.program == "/tool" {
            mounts.push((self.tool.as_ref().unwrap().try_clone()?, "/tool", false));
            if !self.policy.environment.is_empty() {
                // Keep provider environment values out of bwrap's argv and loader.
                let mut args = File::from(rustix::fs::memfd_create(
                    "environment",
                    rustix::fs::MemfdFlags::CLOEXEC,
                )?);
                for (key, value) in &self.policy.environment {
                    write!(args, "--setenv\0{key}\0{value}\0")?;
                }
                args.rewind()?;
                cmd.arg("--args").arg(args.as_raw_fd().to_string());
                environment = Some(args);
            }
        }
        for (file, dest, write) in &mounts {
            cmd.arg(if *write { "--bind-fd" } else { "--ro-bind-fd" })
                .arg(file.as_raw_fd().to_string())
                .arg(dest);
        }
        // Killing the outer monitor during startup can race PID 1 installing
        // its parent-death signal. Pin the namespace init before allowing exec.
        let (info, report) = UnixStream::pair()?;
        info.set_read_timeout(Some(DRAIN))?;
        let (gate, release) = io::pipe()?;
        cmd.arg("--info-fd")
            .arg(report.as_raw_fd().to_string())
            .arg("--block-fd")
            .arg(gate.as_raw_fd().to_string());
        cmd.args(["--remount-ro", "/", "--chdir", "/work", "--"])
            .arg(&launch.program)
            .args(&launch.args);
        // SAFETY: only async-signal-safe fcntl calls in the forked child. Keep
        // the pinned files alive through exec, without changing parent flags.
        unsafe {
            cmd.pre_exec(move || {
                fcntl_setfd(&report, FdFlags::empty())?;
                fcntl_setfd(&gate, FdFlags::empty())?;
                if let Some(file) = &environment {
                    fcntl_setfd(file, FdFlags::empty())?;
                }
                for (file, _, _) in &mounts {
                    fcntl_setfd(file, FdFlags::empty())?;
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        drop(cmd);
        let init = tokio::task::spawn_blocking(move || -> io::Result<OwnedFd> {
            #[derive(Deserialize)]
            #[serde(rename_all = "kebab-case")]
            struct Info {
                child_pid: i32,
            }
            let info: Info = serde_json::from_reader(io::Read::take(info, 4096))?;
            let pid =
                Pid::from_raw(info.child_pid).ok_or_else(|| denied("invalid namespace PID"))?;
            Ok(pidfd_open(pid, PidfdFlags::empty())?)
        })
        .await?;
        if init.is_err() {
            child.kill().await?;
        }
        drop(release);
        Ok((child, init?))
    }

    pub async fn verify(&self) -> io::Result<Report> {
        let mut probe = Launch::new("/usr/bin/python3", ["-I", "-c", include_str!("probe.py")]);
        probe.network = Some(false);
        probe.timeout_ms = Some(5000);
        let mut result = self.exec(probe, None).await?;
        if result.report.status != Status::Completed {
            return Err(denied(
                "bubblewrap or /usr/bin/python3 confinement probe failed",
            ));
        }
        let proof: Proof = serde_json::from_slice(&result.stdout)?;
        if !proof.network_denied
            || !proof.protected_write_denied
            || proof.workspace_writable != result.report.effective.writable
        {
            return Err(denied("effective policy did not match enforcement"));
        }
        result.report.proof = Some(proof);
        Ok(result.report)
    }

    pub async fn exec(
        &self,
        launch: Launch,
        mut cancel: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Execution> {
        let effective = self.resolve(&launch)?;
        if cancel.as_mut().is_some_and(|signal| {
            !matches!(signal.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        }) {
            return Ok(Execution::unlaunched(effective, Status::Cancelled, None));
        }
        let deadline = Instant::now() + Duration::from_millis(effective.timeout_ms.into());
        let (mut child, init) = self.spawn(&launch, &effective, false).await?;
        let stdout = tokio::spawn(capture(child.stdout.take().unwrap()));
        let stderr = tokio::spawn(capture(child.stderr.take().unwrap()));
        let status = tokio::select! {
            biased;
            () = cancelled(cancel) => Status::Cancelled,
            () = sleep_until(deadline) => Status::TimedOut,
            exit = child.wait() => if exit?.success() {Status::Completed} else {Status::Failed},
        };
        let exit_code = reap(&mut child, init).await?;
        let ((stdout, stdout_truncated), (stderr, stderr_truncated)) = timeout(DRAIN, async {
            Ok::<_, io::Error>((stdout.await??, stderr.await??))
        })
        .await??;
        Ok(Execution {
            stdout,
            stderr,
            report: Report {
                effective,
                status,
                exit_code,
                stdout_truncated,
                stderr_truncated,
                proof: None,
                agent: None,
            },
        })
    }
}

pub(crate) async fn capture(mut stream: impl AsyncRead + Unpin) -> io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    (&mut stream)
        .take(CAPTURE as u64)
        .read_to_end(&mut bytes)
        .await?;
    let extra = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
    Ok((bytes, extra != 0))
}

async fn cancelled(cancel: Option<oneshot::Receiver<()>>) {
    match cancel {
        Some(signal) => {
            let _ = signal.await;
        }
        None => std::future::pending().await,
    }
}

async fn reap(child: &mut Child, init: OwnedFd) -> io::Result<Option<i32>> {
    if child.try_wait()?.is_none() {
        match pidfd_send_signal(init, Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(timeout(DRAIN, child.wait()).await??.code())
}

impl Execution {
    pub fn unlaunched(effective: Effective, status: Status, agent: Option<AgentOutcome>) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            report: Report {
                effective,
                status,
                agent,
                exit_code: None,
                proof: None,
                stdout_truncated: false,
                stderr_truncated: false,
            },
        }
    }
}
