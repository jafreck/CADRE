pub(super) use crate::windows::identity;
use crate::windows::{check, open, path, private, wide};
use std::fs::{self, File};
use std::io;
use std::os::windows::io::IntoRawHandle;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Storage::FileSystem::MoveFileW;

pub(super) type Identity = (u32, u32, u32);

pub(super) fn create_dir(parent: &File, name: &str) -> io::Result<File> {
    let entry = path(parent)?.join(name);
    fs::create_dir(&entry)?;
    let file = open(&entry)?;
    private(&file)?;
    Ok(file)
}

pub(in super::super) fn create_file(directory: &File, name: &str) -> io::Result<File> {
    let file = File::create_new(path(directory)?.join(name))?;
    private(&file)?;
    Ok(file)
}

pub(super) fn entry(directory: &File, name: &str) -> io::Result<Identity> {
    let entry = path(directory)?.join(name);
    if entry.symlink_metadata()?.is_symlink() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    identity(&open(&entry)?)
}

pub(super) fn remove(parent: &File, name: &str, command: bool) -> io::Result<()> {
    let entry = path(parent)?.join(name);
    if command {
        fs::remove_dir(entry)
    } else {
        fs::remove_file(entry)
    }
}

pub(super) fn publish(parent: &File, partial: &str, complete: &str) -> io::Result<()> {
    let base = path(parent)?;
    // SAFETY: both terminated paths live through the non-replacing move.
    check(unsafe {
        MoveFileW(
            wide(base.join(partial)).as_ptr(),
            wide(base.join(complete)).as_ptr(),
        )
    })
}

pub(super) fn close(file: File) -> io::Result<()> {
    // SAFETY: transfer the sole handle to CloseHandle to observe close errors.
    check(unsafe { CloseHandle(file.into_raw_handle()) })
}
