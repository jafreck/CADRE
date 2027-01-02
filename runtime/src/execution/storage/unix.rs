//! Private, descriptor-relative creation and no-replace publication of logs.
use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, statat, unlinkat,
};
use std::fs::File;
use std::io;
use std::os::fd::IntoRawFd;
use std::os::unix::fs::MetadataExt;

pub(super) type Identity = (u64, u64);

pub(super) fn identity(file: &File) -> io::Result<Identity> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

pub(super) fn create_dir(parent: &File, name: &str) -> io::Result<File> {
    mkdirat(parent, name, Mode::RWXU)?;
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

pub(super) fn remove(parent: &File, name: &str, command: bool) -> io::Result<()> {
    unlinkat(
        parent,
        name,
        if command {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        },
    )?;
    Ok(())
}

pub(super) fn publish(parent: &File, partial: &str, complete: &str) -> io::Result<()> {
    renameat_with(parent, partial, parent, complete, RenameFlags::NOREPLACE)?;
    Ok(())
}

pub(in super::super) fn create_file(directory: &File, name: &str) -> io::Result<File> {
    Ok(openat(
        directory,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into())
}

pub(super) fn close(file: File) -> io::Result<()> {
    // File::drop ignores delayed close errors. Never retry a potentially reused fd.
    unsafe extern "C" {
        fn close(fd: std::os::fd::RawFd) -> std::ffi::c_int;
    }
    // SAFETY: into_raw_fd transfers sole ownership to this call.
    if unsafe { close(file.into_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn entry(directory: &File, name: &str) -> io::Result<Identity> {
    let entry = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
    #[cfg(target_os = "macos")]
    let device = entry.st_dev as u64;
    #[cfg(target_os = "linux")]
    let device = entry.st_dev;
    Ok((device, entry.st_ino))
}
