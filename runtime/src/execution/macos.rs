//! Seatbelt uses parameters, never interpolated policy paths or shell commands.
use super::Launch;
use super::pipeline::{Plan, text};
pub(super) use super::staging::prepare;
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
pub(super) use tokio::process::Child;
use tokio::process::Command;

pub(super) fn probe() -> io::Result<Launch> {
    Ok(Launch::new(
        "/usr/bin/perl",
        [
            "-e",
            r#"
use strict;
use Fcntl qw(O_WRONLY O_CREAT O_EXCL);
use Socket qw(AF_INET SOCK_STREAM sockaddr_in inet_aton);
my $file = ".cadre-probe-$$";
my $write = sysopen(my $f, $file, O_WRONLY|O_CREAT|O_EXCL);
if ($write) { close $f; unlink $file or die } else { die unless $!{EPERM} || $!{EACCES} }
die if sysopen(my $bad, "$ENV{CADRE_INPUTS}/protected", O_WRONLY|O_CREAT|O_EXCL);
die unless $!{EPERM} || $!{EACCES} || $!{EROFS};
if (socket(my $s, AF_INET, SOCK_STREAM, 0)) {
    die if connect($s, sockaddr_in(443, inet_aton('192.0.2.1')));
    die unless $!{EPERM} || $!{EACCES};
} else { die unless $!{EPERM} || $!{EACCES} }
print '{"networkDenied":true,"protectedWriteDenied":true,"workspaceWritable":', ($write ? 'true' : 'false'), '}';
"#,
        ],
    ))
}

pub(super) fn temporary() -> io::Result<TempDir> {
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/private/tmp")
}

pub(super) fn runtime_paths() -> io::Result<[PathBuf; 2]> {
    Ok(["/usr/bin".into(), "/bin".into()])
}

pub(super) struct Guard {
    command: Command,
    group: Option<Pid>,
    monitor: Option<Child>,
}

impl Guard {
    pub(super) fn new(plan: &Plan, base: &Path, work: &Path) -> io::Result<Self> {
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command
            .env_clear()
            .envs(&plan.environment)
            .current_dir(work)
            .kill_on_drop(true);
        let mut profile = String::from(
            r#"(version 1)
(deny default)
(allow process-exec process-fork sysctl-read file-read-metadata)
(allow signal (target same-sandbox))
(allow file-read* (literal "/") (literal "/dev/null") (literal "/dev/random") (literal "/dev/urandom"))
(allow file-write-data (literal "/dev/null"))
(allow file-read* file-map-executable (subpath "/System") (subpath "/usr/lib")
    (subpath "/usr/bin") (subpath "/bin") (literal (param "PROGRAM"))
    (subpath (param "BASE")) (subpath (param "CANDIDATE")) (subpath (param "WORK")))
(allow file-write* (subpath (param "HOME")) (subpath (param "TMPDIR")))
(deny network*)
"#,
        );
        for (name, path) in [
            ("BASE", text(base)?),
            ("PROGRAM", text(&plan.program)?),
            ("WORK", text(work)?),
            ("CANDIDATE", &plan.environment["CADRE_CANDIDATE"]),
            ("HOME", &plan.environment["HOME"]),
            ("TMPDIR", &plan.environment["TMPDIR"]),
            ("GIT", text(&work.join(".git"))?),
        ] {
            command.arg("-D").arg(format!("{name}={path}"));
        }
        if plan.writable || plan.scratch {
            profile.push_str(
                r#"
(allow file-write* (subpath (param "WORK")))
(deny file-write* (literal (param "WORK")) (subpath (param "GIT")))
(deny file-link)
"#,
            );
        }
        if plan.network {
            profile.push_str(r#"
(allow system-socket (socket-domain AF_INET) (socket-domain AF_INET6))
(allow network-outbound (remote ip "*:*") (literal "/private/var/run/mDNSResponder"))
(allow network-bind network-inbound (local ip "*:*"))
(allow mach-lookup (global-name "com.apple.dnssd.service") (global-name "com.apple.trustd.agent"))
(allow file-read* (subpath "/private/etc/ssl") (literal "/private/etc/hosts") (literal "/private/etc/resolv.conf"))
"#);
        }
        for (index, socket) in plan.sockets.iter().enumerate() {
            command
                .arg("-D")
                .arg(format!("SOCKET{index}={}", text(&socket.endpoint())?));
            let endpoint = format!("(literal (param \"SOCKET{index}\"))");
            profile.push_str("\n(allow system-socket (socket-domain AF_UNIX))\n");
            if plan.server {
                profile.push_str(&format!("(allow file-read* file-write* {endpoint})\n(allow network-bind network-inbound (local unix-socket {endpoint}))\n"));
            } else {
                profile.push_str(&format!("(allow file-read* {endpoint})\n(allow network-outbound (remote unix-socket {endpoint}))\n"));
            }
        }
        command.arg("-p").arg(profile);
        Ok(Self {
            command,
            group: None,
            monitor: None,
        })
    }

    pub(super) fn launch(mut self, plan: Plan, _: &Path) -> io::Result<(Self, Child, u32)> {
        // Keep the group ID owned even after the tool exits. Only this runtime
        // holds the writer; EOF also tears down the group on abrupt host exit.
        let monitor = Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "read -r _; kill -KILL 0"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let pid = monitor
            .id()
            .ok_or_else(|| io::Error::other("missing monitor ID"))?;
        self.group = Pid::from_raw(pid as i32);
        self.monitor = Some(monitor);
        let child = self
            .command
            .process_group(pid as i32)
            .arg(plan.program)
            .args(plan.args)
            .stdin(if plan.interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("missing process ID"))?;
        Ok((self, child, pid))
    }

    pub(super) async fn stop(
        &mut self,
        child: &mut Child,
        stage: &mut &'static str,
    ) -> io::Result<Option<i32>> {
        let group = self.group.unwrap();
        match kill_process_group(group, Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => (),
            Err(e) => return Err(e.into()),
        }
        *stage = "waitChild";
        let status = child.wait().await?;
        *stage = "waitMonitor";
        self.monitor.as_mut().unwrap().wait().await?;
        *stage = "waitProcessGroup";
        wait_for_group_exit(|| test_kill_process_group(group)).await?;
        self.group = None;
        Ok(status.code())
    }
}

async fn wait_for_group_exit(mut probe: impl FnMut() -> rustix::io::Result<()>) -> io::Result<()> {
    loop {
        match probe() {
            Err(Errno::SRCH) => return Ok(()),
            // Darwin's killpg1 skips zombies. EPERM can mean the group still
            // exists with no signalable members; only ESRCH proves it is gone.
            Ok(()) | Err(Errno::PERM) => tokio::time::sleep(Duration::from_millis(10)).await,
            Err(e) => return Err(e.into()),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(group) = self.group {
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

#[tokio::test]
async fn teardown_requires_a_missing_group_after_transient_permission_denial() {
    let mut results = [Ok(()), Err(Errno::PERM), Err(Errno::SRCH)].into_iter();
    wait_for_group_exit(|| results.next().unwrap())
        .await
        .unwrap();
    assert!(results.next().is_none());
    let error = wait_for_group_exit(|| Err(Errno::INVAL)).await.unwrap_err();
    assert_eq!(error.raw_os_error(), Some(Errno::INVAL.raw_os_error()));
}
