//! Pinned Linux workspace directories, branch locks and trusted Git process.
use crate::execution::capture;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustix::fs::{Mode, OFlags, openat};
use std::fs::{DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

pub(super) fn token() -> io::Result<String> {
    let mut bytes = [0; 24];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn verify_dir(path: &Path, fd: &File) -> io::Result<()> {
    let pinned = fd.metadata()?;
    let now = path.metadata()?;
    if path.canonicalize()? != path
        || !now.is_dir()
        || now.ino() != pinned.ino()
        || now.dev() != pinned.dev()
    {
        return Err(io::Error::other("workspace directory changed"));
    }
    Ok(())
}

pub(super) fn branch_lock(common: &File, name: &str) -> io::Result<File> {
    Ok(File::from(openat(
        common,
        name,
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?))
}

pub(super) fn create_private(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

pub(super) async fn run(cwd: &Path, args: &[&str]) -> io::Result<String> {
    let mut child = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.allow=never",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let result = timeout(Duration::from_secs(10), async {
        tokio::try_join!(child.wait(), capture(stdout))
    })
    .await;
    if result.is_err() {
        let _ = child.kill().await;
    }
    let (exit, (bytes, truncated)) = result??;
    if !exit.success() || truncated {
        return Err(io::Error::other("Git operation failed or output too large"));
    }
    String::from_utf8(bytes)
        .map(|s| s.trim_end_matches('\n').to_owned())
        .map_err(io::Error::other)
}
