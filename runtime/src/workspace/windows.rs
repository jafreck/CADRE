use crate::execution::Policy;
use crate::windows::{canonical, identity, open, path, system};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

pub(super) fn normalize(mut policy: Policy) -> io::Result<Policy> {
    for grant in std::iter::once(&mut policy.root)
        .chain(&mut policy.transcript_directory)
        .chain(&mut policy.command_directory)
        .chain(policy.inputs.values_mut())
        .chain(policy.toolchains.values_mut())
        .chain(policy.tools.values_mut().map(|tool| &mut tool.executable))
    {
        *grant = canonical(grant)?;
    }
    Ok(policy)
}

pub(super) fn token() -> io::Result<String> {
    let mut bytes = [0; 24];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn verify_dir(name: &Path, pinned: &File) -> io::Result<()> {
    let current = open(name)?;
    if !current.metadata()?.is_dir() || identity(&current)? != identity(pinned)? {
        return Err(io::Error::other("workspace directory changed"));
    }
    Ok(())
}

pub(super) fn branch_lock(common: &File, name: &str) -> io::Result<File> {
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
    if name.starts_with("cadre-checkout-.private-") {
        // Disposable checkouts have unique names and are never resumed.
        flags |= windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(flags)
        .open(path(common)?.join(name))?;
    identity(&lock)?;
    Ok(lock)
}

pub(super) fn create_private(path: &Path) -> io::Result<()> {
    std::fs::create_dir(path)
}

pub(super) fn git_command() -> io::Result<tokio::process::Command> {
    // Never resolve Git against the checkout or the inherited search path.
    let system = system()?;
    let programs = std::env::var_os("ProgramFiles").ok_or(io::ErrorKind::NotFound)?;
    let git = canonical(&Path::new(&programs).join("Git/cmd/git.exe"))?;
    let mut command = tokio::process::Command::new(&git);
    command
        .env_clear()
        .env("SystemRoot", system.parent().unwrap())
        .env(
            "PATH",
            std::env::join_paths([git.parent().unwrap(), &system]).map_err(io::Error::other)?,
        )
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .args([
            "-c",
            "core.hooksPath=NUL",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.longpaths=true",
        ]);
    Ok(command)
}
