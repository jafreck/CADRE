//! Bubblewrap construction, gated namespace startup and pidfd-based teardown.
use super::grants::below;
use super::services::Group;
use super::socket::Socket;
use super::{DRAIN, Effective, Launch, Sandbox, Status, denied};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde::Deserialize;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Stdio;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;

pub(super) const RUNTIME: [&str; 3] = ["/usr/bin", "/usr/lib", "/usr/lib64"];
pub(super) const WORK: &str = "/work";
pub(super) const PROBE_FAILED: &str = "bubblewrap or /usr/bin/python3 confinement probe failed";

pub(super) fn probe() -> Launch {
    Launch::new(
        "/usr/bin/python3",
        ["-I", "-c", include_str!("../probe.py")],
    )
}

pub(super) enum Role<'a> {
    Agent,
    Command,
    Service(&'a Socket),
}

pub(super) enum Startup {
    Interrupted(Status),
    Running(Process),
}

pub(super) struct Process {
    pub(super) child: Child,
    init: OwnedFd,
    pub(super) pid: Pid,
}

impl Sandbox {
    pub(super) async fn spawn(
        &self,
        launch: &Launch,
        effective: &Effective,
        role: Role<'_>,
        group: &mut Group,
    ) -> io::Result<Startup> {
        if let Some(status) = group.pending() {
            return Ok(Startup::Interrupted(status));
        }
        let (mut cmd, info, release) = self.bubblewrap(launch, effective, role, &group.sockets)?;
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

    fn bubblewrap(
        &self,
        launch: &Launch,
        effective: &Effective,
        role: Role<'_>,
        sockets: &[Socket],
    ) -> io::Result<(Command, tokio::net::UnixStream, io::PipeWriter)> {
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
            cmd.args(["--size", scratch_size, "--tmpfs", WORK]);
            "/candidate"
        } else {
            WORK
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
                for socket in sockets {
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
        cmd.args(["--remount-ro", "/", "--chdir", WORK, "--"]);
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
        Ok((cmd, info, release))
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

impl Process {
    pub(super) async fn reap(mut self) -> io::Result<Option<i32>> {
        // The outer monitor's exit alone does not prove PID 1 is gone.
        match pidfd_send_signal(self.init, Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(timeout(DRAIN, self.child.wait()).await??.code())
    }
}
