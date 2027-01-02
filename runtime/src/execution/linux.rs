//! Bubblewrap construction, gated namespace startup and pidfd-based teardown.
use super::grants::below;
use super::pipeline::{Plan, Process};
use super::{DRAIN, Launch, denied};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde::Deserialize;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncReadExt;
pub(super) use tokio::process::Child;
use tokio::process::Command;
use tokio::time::timeout;

pub(super) const RUNTIME: [&str; 3] = ["/usr/bin", "/usr/lib", "/usr/lib64"];
const WORK: &str = "/work";

pub(super) fn runtime_paths() -> io::Result<[PathBuf; 2]> {
    Ok(["/usr/bin".into(), "/bin".into()])
}

pub(super) fn probe() -> io::Result<Launch> {
    Ok(Launch::new(
        "/usr/bin/python3",
        ["-I", "-c", include_str!("../probe.py")],
    ))
}

pub(super) struct Guard(OwnedFd);

pub(super) struct Prepared {
    process: Process,
    release: io::PipeWriter,
}

pub(super) async fn prepare(
    plan: Plan,
    _: tokio::sync::oneshot::Sender<()>,
) -> io::Result<Prepared> {
    let (mut cmd, info, release) = plan.bubblewrap()?;
    let mut child = cmd.spawn()?;
    drop(cmd);
    let (pid, init) = match namespace(info).await {
        Ok(init) => init,
        Err(error) => {
            child.kill().await?;
            return Err(error);
        }
    };
    Ok(Prepared {
        process: Process {
            child,
            pid: pid.as_raw_nonzero().get() as u32,
            guard: Guard(init),
            cwd: WORK.into(),
        },
        release,
    })
}

impl Prepared {
    pub(super) fn launch(self) -> io::Result<Process> {
        drop(self.release);
        Ok(self.process)
    }

    pub(super) async fn discard(self) -> io::Result<()> {
        let mut stage = "terminate";
        self.process.reap(&mut stage).await?;
        Ok(())
    }
}

impl Plan {
    fn bubblewrap(mut self) -> io::Result<(Command, tokio::net::UnixStream, io::PipeWriter)> {
        let base = Path::new("/");
        let dest = if self.scratch { "/candidate" } else { WORK };
        self.set_paths(base, Path::new(WORK), Path::new(dest))?;
        let mut cmd = Command::new("/usr/bin/bwrap");
        cmd.env_clear()
            .kill_on_drop(true)
            .stdin(if self.interactive {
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
        if self.network {
            cmd.arg("--share-net");
        }
        for path in RUNTIME {
            cmd.args(["--ro-bind", path, path]);
        }
        // Standalone agent binaries can unpack their runtime into private scratch.
        let scratch_size = if self.program == Path::new("/tool") || self.scratch {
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
            "CADRE_SERVICES",
            "/services",
        ]);
        if self.scratch {
            cmd.args(["--size", scratch_size, "--tmpfs", WORK]);
        }
        let mut mounts = vec![(self.work, PathBuf::from(dest), self.writable)];
        if self.writable || self.scratch {
            match below(&mounts[0].0, Path::new(".git")) {
                Ok(git) => mounts.push((git, "/work/.git".into(), false)),
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        mounts.extend(
            self.files
                .into_iter()
                .map(|(file, dest)| (file, base.join(dest), false)),
        );
        for socket in &self.sockets {
            mounts.push((
                socket.pin.try_clone()?,
                socket.directory_in_child(),
                self.server,
            ));
        }
        // Keep provider environment values out of bwrap's argv and loader.
        let mut environment = File::from(rustix::fs::memfd_create(
            "environment",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?);
        for (key, value) in self.environment {
            write!(environment, "--setenv\0{key}\0{value}\0")?;
        }
        environment.rewind()?;
        cmd.arg("--args").arg(environment.as_raw_fd().to_string());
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
        if self.scratch {
            // Copy only inside the namespace. Keep .git on its own read-only
            // mount and pass candidate filenames and user argv as data.
            cmd.args([
                "/usr/bin/sh",
                "-ec",
                r#"/usr/bin/find /candidate -mindepth 1 -maxdepth 1 ! -name .git -exec /usr/bin/cp -RP --preserve=mode,timestamps,links -t /work -- {} +; exec "$@""#,
                "scratch",
            ]);
        }
        cmd.arg(self.program).args(self.args);
        // SAFETY: only async-signal-safe fcntl calls in the forked child. Keep
        // the pinned files alive through exec, without changing parent flags.
        unsafe {
            cmd.pre_exec(move || {
                fcntl_setfd(&report, FdFlags::empty())?;
                fcntl_setfd(&gate, FdFlags::empty())?;
                fcntl_setfd(&environment, FdFlags::empty())?;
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

impl Guard {
    pub(super) async fn stop(
        &mut self,
        child: &mut Child,
        stage: &mut &'static str,
    ) -> io::Result<Option<i32>> {
        // The outer monitor's exit alone does not prove PID 1 is gone.
        match pidfd_send_signal(&self.0, Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
        *stage = "waitChild";
        Ok(child.wait().await?.code())
    }
}
