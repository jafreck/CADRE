//! Private, descriptor-relative creation and no-replace publication of logs.
use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, statat, unlinkat,
};
use rustix::io::Errno;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::fs::MetadataExt;

pub(super) struct Artifact {
    directory: File,
    partial: String,
    complete: String,
}

impl Artifact {
    pub(super) fn create(directory: &File, id: &str) -> io::Result<(Self, File)> {
        Self::claim(directory, id, "transcript", AtFlags::empty(), create_file)
    }

    pub(super) fn command(parent: &File, id: &str) -> io::Result<(Self, File)> {
        Self::claim(parent, id, "command", AtFlags::REMOVEDIR, |parent, name| {
            mkdirat(parent, name, Mode::RWXU)?;
            Ok(openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into())
        })
    }

    fn claim(
        directory: &File,
        id: &str,
        suffix: &str,
        remove: AtFlags,
        create: fn(&File, &str) -> io::Result<File>,
    ) -> io::Result<(Self, File)> {
        if !super::policy::valid_name(id, b"") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let directory = directory.try_clone()?;
        let partial = format!("{id}.partial");
        let complete = format!("{id}.{suffix}");
        let file = create(&directory, &partial)?;
        // Claim the partial first: a concurrent finalization cannot slip between
        // checking the complete name and claiming the same ID.
        match statat(&directory, &complete, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            other => {
                let _ = unlinkat(&directory, &partial, remove);
                other?;
                return Err(io::ErrorKind::AlreadyExists.into());
            }
        }

        Ok((
            Self {
                directory,
                partial,
                complete,
            },
            file,
        ))
    }

    pub(super) fn finish(&self, file: File) -> io::Result<()> {
        sync_close(file, &self.directory, &self.partial)
    }

    pub(super) fn publish(self) -> io::Result<()> {
        renameat_with(
            &self.directory,
            &self.partial,
            &self.directory,
            &self.complete,
            RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }
}

pub(super) fn create_file(directory: &File, name: &str) -> io::Result<File> {
    Ok(openat(
        directory,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into())
}

pub(super) fn sync_close(mut file: File, directory: &File, name: &str) -> io::Result<()> {
    file.flush()?;
    file.sync_all()?;
    let metadata = file.metadata()?;
    // File::drop ignores delayed close errors. Linux consumes the fd even on
    // error; do not retry. rustix's checked close requires its try_close feature.
    unsafe extern "C" {
        fn close(fd: std::os::fd::RawFd) -> std::ffi::c_int;
    }
    // SAFETY: into_raw_fd transfers sole ownership to this call.
    if unsafe { close(file.into_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let entry = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if (entry.st_dev, entry.st_ino) != (metadata.dev(), metadata.ino()) {
        return Err(io::Error::other("recording entry changed"));
    }
    Ok(())
}
