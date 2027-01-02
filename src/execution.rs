//! Linux execution boundary. Both commands and ACP use the same pinned mounts.
mod acp;
mod command_log;
mod services;
mod transcript;
pub use acp::{Agent, AgentOutcome, AgentOutput, OutputRequest, Transcript, Usage};
use rustix::fs::{AtFlags, Mode, OFlags, ResolveFlags, StatxFlags, openat2, statx};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use services::Group;
pub use services::Service;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Metadata};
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
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};

pub const CAPTURE: usize = 65536;
pub const DEFAULT_RESULT_BYTES: usize = 8 * 1024 * 1024;
const DRAIN: Duration = Duration::from_secs(2);
const RUNTIME: [&str; 3] = ["/usr/bin", "/usr/lib", "/usr/lib64"];

#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub root: PathBuf,
    #[serde(rename = "transcriptDirectory")]
    pub transcript_directory: Option<PathBuf>,
    #[serde(rename = "commandDirectory")]
    pub command_directory: Option<PathBuf>,
    #[serde(rename = "maxResultBytes")]
    pub max_result_bytes: Option<usize>,
    #[serde(default)]
    pub writable: bool,
    #[serde(default)]
    pub network: bool,
    pub tool: Option<PathBuf>,
    #[serde(default)]
    pub inputs: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub toolchains: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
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
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub toolchains: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub scratch: bool,
    pub log: Option<String>,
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
            inputs: Vec::new(),
            toolchains: Vec::new(),
            evidence: Vec::new(),
            services: Vec::new(),
            scratch: false,
            log: None,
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
    pub inputs: Vec<String>,
    pub toolchains: Vec<String>,
    pub evidence: Vec<String>,
    pub services: Vec<String>,
    pub scratch: bool,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<CommandLog>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_error: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandLog {
    pub id: String,
    pub complete: bool,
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
    inputs: BTreeMap<String, File>,
    toolchains: BTreeMap<String, File>,
    logs: Option<File>,
    command_logs: Option<File>,
    policy: Policy,
}

enum Role<'a> {
    Agent,
    Command,
    Service(&'a services::Socket),
}

enum Startup {
    Interrupted(Status),
    Running(Process),
}

struct Process {
    child: Child,
    init: OwnedFd,
    pid: Pid,
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
    saved: bool,
}

#[derive(Default)]
struct Settlement {
    exit_code: Option<i32>,
    stdout: Capture,
    stderr: Capture,
    cleanup_error: bool,
}

fn denied(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

fn pin(path: &Path, valid: fn(&Metadata) -> bool) -> io::Result<File> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path.canonicalize()?.as_os_str() != path.as_os_str()
    {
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
    if !valid(&meta) || (meta.is_file() && meta.nlink() != 1) {
        return Err(denied("invalid authorized file type"));
    }
    Ok(file)
}

fn private_directory(path: &Path) -> io::Result<File> {
    pin(path, |meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o7777 == 0o700
    })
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

fn valid_name(name: &str, extra: &[u8]) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') || extra.contains(&byte)
        })
}

fn validate_mounts(policy: &Policy) -> io::Result<()> {
    let mut reserved = vec![policy.root.as_path()];
    reserved.extend(policy.tool.as_deref());
    reserved.extend(RUNTIME.map(Path::new));
    for path in policy
        .transcript_directory
        .iter()
        .chain(&policy.command_directory)
        .chain(policy.inputs.values())
        .chain(policy.toolchains.values())
    {
        if path.parent() == Some(Path::new("/"))
            || std::env::var_os("HOME").is_some_and(|home| path == Path::new(&home))
            || ["/dev", "/proc", "/sys", "/run", "/etc", "/boot"]
                .iter()
                .any(|root| path.starts_with(root))
            || path.iter().any(|part| {
                matches!(
                    part.to_str(),
                    Some(".git" | ".ssh" | ".gnupg" | ".aws" | ".kube" | ".docker")
                )
            })
            || reserved
                .iter()
                .any(|other| path.starts_with(other) || other.starts_with(path))
        {
            return Err(denied("expected separate, non-sensitive grants"));
        }
        reserved.push(path);
    }
    Ok(())
}

// Canonical paths cannot distinguish two bind mounts of the same tree.
// Require one view per filesystem so separate grants cannot alias each other.
fn check_mount_aliases<'a>(files: impl Iterator<Item = &'a File>) -> io::Result<()> {
    let mut mounts = BTreeMap::new();
    for file in files {
        let stat = statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
        let device = (stat.stx_dev_major, stat.stx_dev_minor);
        if stat.stx_mask & StatxFlags::MNT_ID.bits() == 0
            || mounts
                .insert(device, stat.stx_mnt_id)
                .is_some_and(|id| id != stat.stx_mnt_id)
        {
            return Err(denied("ambiguous mount aliases"));
        }
    }
    Ok(())
}

fn select(names: &[String], allowed: impl Fn(&str) -> bool) -> io::Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !allowed(name) || !seen.insert(name) {
            return Err(denied("invalid, duplicate or unauthorized grant"));
        }
    }
    Ok(names.to_vec())
}

impl Sandbox {
    pub fn new(policy: Policy) -> io::Result<Arc<Self>> {
        if policy
            .max_result_bytes
            .is_some_and(|n| n == 0 || n > (u32::MAX as usize - 65536) / 6)
        {
            return Err(denied("invalid result budget"));
        }
        validate_mounts(&policy)?;
        for (name, service) in &policy.services {
            service.validate(name)?;
        }
        let root = pin(&policy.root, Metadata::is_dir)?;
        let tool = policy
            .tool
            .as_deref()
            .map(|p| pin(p, Metadata::is_file))
            .transpose()?;
        let logs = policy
            .transcript_directory
            .as_deref()
            .map(private_directory)
            .transpose()?;
        let command_logs = policy
            .command_directory
            .as_deref()
            .map(private_directory)
            .transpose()?;
        let mut inputs = BTreeMap::new();
        let mut toolchains = BTreeMap::new();
        for (name, path) in &policy.inputs {
            if !valid_name(name, b".") {
                return Err(denied("invalid input name"));
            }
            let file = pin(path, |meta| meta.is_file() || meta.is_dir())?;
            inputs.insert(name.clone(), file);
        }
        for (name, path) in &policy.toolchains {
            if !valid_name(name, b".") {
                return Err(denied("invalid toolchain name"));
            }
            let dir = pin(path, Metadata::is_dir)?;
            if !below(&dir, Path::new("bin"))?.metadata()?.is_dir() {
                return Err(denied("expected a toolchain bin directory"));
            }
            toolchains.insert(name.clone(), dir);
        }
        if logs.is_some() || command_logs.is_some() || !inputs.is_empty() || !toolchains.is_empty()
        {
            check_mount_aliases(
                std::iter::once(&root)
                    .chain(&tool)
                    .chain(inputs.values())
                    .chain(toolchains.values())
                    .chain(&logs)
                    .chain(&command_logs),
            )?;
        }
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
            inputs,
            toolchains,
            logs,
            command_logs,
            policy,
        }))
    }

    fn evidence(&self, id: &str) -> io::Result<[(File, &'static str); 2]> {
        let logs = self
            .command_logs
            .as_ref()
            .filter(|_| valid_name(id, b""))
            .ok_or_else(|| denied("invalid command evidence grant"))?;
        let dir = below(logs, Path::new(&format!("{id}.command")))?;
        let stream = |name| {
            let file = below(&dir, Path::new(name))?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(denied("expected a finalized command stream"));
            }
            Ok((file, name))
        };
        Ok([stream("stdout")?, stream("stderr")?])
    }

    pub fn resolve(&self, launch: &Launch) -> io::Result<Effective> {
        let allow_write = self.policy.writable && !launch.scratch;
        let allow_network = self.policy.network && !launch.scratch;
        let writable = launch.writable.unwrap_or(allow_write);
        let network = launch.network.unwrap_or(allow_network);
        let timeout_ms = launch.timeout_ms.unwrap_or(30000);
        let directory = launch.directory.clone().unwrap_or_else(|| ".".into());
        if (network && !allow_network)
            || (writable && !allow_write)
            || (!launch.services.is_empty() && (writable || network || launch.services.len() > 3))
            || !(1..=3_600_000).contains(&timeout_ms)
            || launch.args.iter().any(|arg| arg.contains('\0'))
            || launch
                .log
                .as_ref()
                .is_some_and(|id| self.command_logs.is_none() || !valid_name(id, b""))
            || directory.components().any(|part| match part {
                Component::CurDir => false,
                Component::Normal(name) => name == ".git",
                _ => true,
            })
        {
            return Err(denied("launch exceeds authorized policy"));
        }
        let inputs = select(&launch.inputs, |name| self.inputs.contains_key(name))?;
        let toolchains = select(&launch.toolchains, |name| {
            self.toolchains.contains_key(name)
        })?;
        // Resolve before opening any recorder; pin again at spawn for the actual bind.
        let evidence = select(&launch.evidence, |id| self.evidence(id).is_ok())?;
        let services = select(&launch.services, |name| {
            self.policy.services.contains_key(name)
        })?;
        for name in &services {
            self.check_program(&self.policy.services[name].program, &[])?;
        }
        self.check_program(&launch.program, &toolchains)?;
        Ok(Effective {
            directory,
            writable,
            network,
            timeout_ms,
            inputs,
            toolchains,
            evidence,
            services,
            scratch: launch.scratch,
        })
    }

    fn check_program(&self, program: &str, toolchains: &[String]) -> io::Result<()> {
        let meta = if program == "/tool" {
            self.tool
                .as_ref()
                .ok_or_else(|| denied("missing tool grant"))?
                .metadata()?
        } else if Path::new(program).parent() == Some(Path::new("/usr/bin")) {
            Path::new(program).metadata()?
        } else if let Some((name, file)) = program
            .strip_prefix("/tools/")
            .and_then(|path| path.split_once("/bin/"))
        {
            if !toolchains.iter().any(|grant| grant == name) || !valid_name(file, b".+") {
                return Err(denied("expected a selected toolchain executable"));
            }
            below(&self.toolchains[name], &Path::new("bin").join(file))?.metadata()?
        } else {
            return Err(denied("expected a runtime program or authorized tool"));
        };
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return Err(denied("not an executable file"));
        }
        Ok(())
    }

    async fn spawn(
        &self,
        launch: &Launch,
        effective: &Effective,
        role: Role<'_>,
        group: &mut Group,
    ) -> io::Result<Startup> {
        if let Some(status) = group.pending() {
            return Ok(Startup::Interrupted(status));
        }
        let interactive = matches!(role, Role::Agent);
        if interactive
            && (effective.scratch || launch.log.is_some() || !effective.services.is_empty())
        {
            return Err(denied(
                "scratch, command logs and services are command-only",
            ));
        }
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
        for path in RUNTIME {
            cmd.args(["--ro-bind", path, path]);
        }
        // Standalone agent binaries can unpack their runtime into private scratch.
        let scratch_size = if launch.program == "/tool" || effective.scratch {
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
            scratch_size,
            "--tmpfs",
            "/tmp",
            "--size",
            scratch_size,
            "--tmpfs",
            "/home",
            "--setenv",
            "HOME",
            "/home",
            "--setenv",
            "TMPDIR",
            "/tmp",
        ]);
        let dest = if effective.scratch {
            cmd.args(["--size", scratch_size, "--tmpfs", "/work"]);
            "/candidate"
        } else {
            "/work"
        };
        let mut mounts = vec![(work, dest.to_owned(), effective.writable)];
        if effective.writable || effective.scratch {
            match below(&mounts[0].0, Path::new(".git")) {
                Ok(git) => mounts.push((git, "/work/.git".to_owned(), false)),
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut path = String::new();
        for name in &effective.toolchains {
            let dest = format!("/tools/{name}");
            path.push_str(&dest);
            path.push_str("/bin:");
            mounts.push((self.toolchains[name].try_clone()?, dest, false));
        }
        path.push_str("/usr/bin:/bin");
        cmd.args(["--setenv", "PATH", &path]);
        for name in &effective.inputs {
            let file = self.inputs[name].try_clone()?;
            mounts.push((file, format!("/inputs/{name}"), false));
        }
        for id in &effective.evidence {
            for (file, stream) in self.evidence(id)? {
                mounts.push((file, format!("/evidence/{id}/{stream}"), false));
            }
        }
        match role {
            Role::Agent => {}
            Role::Command => {
                for socket in &group.sockets {
                    mounts.push(socket.mount(false)?);
                }
            }
            Role::Service(socket) => mounts.push(socket.mount(true)?),
        }
        let mut environment = None;
        if launch.program == "/tool" {
            mounts.push((
                self.tool.as_ref().unwrap().try_clone()?,
                "/tool".into(),
                false,
            ));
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
        info.set_nonblocking(true)?;
        let info = tokio::net::UnixStream::from_std(info)?;
        let (gate, release) = io::pipe()?;
        cmd.arg("--info-fd")
            .arg(report.as_raw_fd().to_string())
            .arg("--block-fd")
            .arg(gate.as_raw_fd().to_string());
        cmd.args(["--remount-ro", "/", "--chdir", "/work", "--"]);
        if effective.scratch {
            // Copy only inside the namespace. Keep .git on its own read-only
            // mount and pass candidate filenames and user argv as data.
            cmd.args([
                "/usr/bin/sh",
                "-ec",
                r#"/usr/bin/find /candidate -mindepth 1 -maxdepth 1 ! -name .git -exec /usr/bin/cp -RP --preserve=mode,timestamps,links -t /work -- {} +; exec "$@""#,
                "scratch",
            ]);
        }
        cmd.arg(&launch.program).args(&launch.args);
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
        // Even on cancellation, finish acquiring the pidfd. Dropping `release`
        // while the namespace is alive would let the user program execute.
        let (pid, init) = match namespace(info).await {
            Ok(init) => init,
            Err(error) => {
                child.kill().await?;
                return match group.pending() {
                    Some(status) => Ok(Startup::Interrupted(status)),
                    None => Err(error),
                };
            }
        };
        let process = Process { child, init, pid };
        if let Some(status) = group.pending() {
            process.reap().await?;
            return Ok(Startup::Interrupted(status));
        }
        drop(release);
        Ok(Startup::Running(process))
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
        cancel: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Execution> {
        let effective = self.resolve(&launch)?;
        let mut group = Group::new(&effective, cancel);
        if let Some(status) = group.pending() {
            return Ok(Execution::unlaunched(effective, status, None));
        }
        let result = self.run_command(launch, effective, &mut group).await;
        // A launch or recording error must not drop a sibling's reaping future.
        let service_error = group.finish().await;
        let mut execution = result?;
        execution.report.service_error = service_error;
        if service_error.is_some() && execution.report.status == Status::Completed {
            execution.report.status = Status::Failed;
        }
        Ok(execution)
    }

    async fn run_command(
        &self,
        launch: Launch,
        effective: Effective,
        group: &mut Group,
    ) -> io::Result<Execution> {
        let mut recorder = match launch.log.as_deref() {
            Some(id) => {
                let directory = self
                    .command_logs
                    .as_ref()
                    .ok_or_else(|| denied("no command log grant"))?;
                Some(command_log::Recorder::open(directory, id).await?)
            }
            None => None,
        };
        if let Err(status) = group.start(self, &effective).await {
            return Ok(Execution::unlaunched(effective, status, None));
        }
        let mut process = match self
            .spawn(&launch, &effective, Role::Command, group)
            .await?
        {
            Startup::Interrupted(status) => {
                return Ok(Execution::unlaunched(effective, status, None));
            }
            Startup::Running(process) => process,
        };
        let sink = recorder.as_ref().map(command_log::Recorder::sink);
        let stdout = tokio::spawn(drain(
            process.child.stdout.take().unwrap(),
            sink.clone(),
            2,
            CAPTURE,
        ));
        let stderr = tokio::spawn(drain(
            process.child.stderr.take().unwrap(),
            sink,
            3,
            CAPTURE,
        ));
        let status = tokio::select! {
            biased;
            status = group.interrupted() => status,
            () = async { recorder.as_mut().unwrap().failed().await }, if recorder.is_some() => Status::Failed,
            exit = process.child.wait() => if exit.is_ok_and(|code| code.success()) {Status::Completed} else {Status::Failed},
        };
        group.stop();
        let settled = process.settle(stdout, stderr).await;
        let log = if let Some(writer) = recorder {
            Some(CommandLog {
                id: launch.log.unwrap(),
                complete: writer.finish(settled.recorded()).await.is_ok(),
            })
        } else {
            None
        };
        Ok(settled.execution(effective, status, None, log))
    }
}

async fn namespace(info: tokio::net::UnixStream) -> io::Result<(Pid, OwnedFd)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct Info {
        child_pid: i32,
    }
    let mut bytes = Vec::new();
    timeout(DRAIN, info.take(4096).read_to_end(&mut bytes)).await??;
    let info: Info = serde_json::from_slice(&bytes)?;
    let pid = Pid::from_raw(info.child_pid).ok_or_else(|| denied("invalid namespace PID"))?;
    Ok((pid, pidfd_open(pid, PidfdFlags::empty())?))
}

pub(crate) async fn capture(stream: impl AsyncRead + Unpin) -> io::Result<(Vec<u8>, bool)> {
    let output = drain(stream, None, 2, CAPTURE).await?;
    Ok((output.bytes, output.truncated))
}

async fn drain(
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
    async fn reap(mut self) -> io::Result<Option<i32>> {
        // The outer monitor's exit alone does not prove PID 1 is gone.
        match pidfd_send_signal(self.init, Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(timeout(DRAIN, self.child.wait()).await??.code())
    }

    async fn settle(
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
    fn recorded(&self) -> bool {
        !self.cleanup_error && self.stdout.saved && self.stderr.saved
    }

    fn execution(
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
