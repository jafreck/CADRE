//! A missing workspace driver must not consult PATH or touch the filesystem.
use std::fs::File;
use std::io;
use std::path::Path;

pub(super) fn token() -> io::Result<String> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn verify_dir(_: &Path, _: &File) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn branch_lock(_: &File, _: &str) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn create_private(_: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) async fn run(_: &Path, _: &[&str]) -> io::Result<String> {
    Err(io::ErrorKind::Unsupported.into())
}
