//! Pinned Unix workspace directories and branch locks.
use rustix::fs::{Mode, OFlags, openat};
use std::fs::{DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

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

pub(super) fn git_command() -> io::Result<tokio::process::Command> {
    let mut command = tokio::process::Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "core.hooksPath=/dev/null"]);
    Ok(command)
}
