//! Common claim, completion and no-replace publication for both recording formats.
#[cfg_attr(unix, path = "storage/unix.rs")]
#[cfg_attr(windows, path = "storage/windows.rs")]
mod fs;
pub(super) use fs::create_file;
use std::fs::File;
use std::io::{self, Write};

pub(super) struct Artifact {
    directory: File,
    partial: String,
    complete: String,
    id: fs::Identity,
}

impl Artifact {
    pub(super) fn create(parent: &File, id: &str) -> io::Result<(Self, File)> {
        Self::claim(parent, id, false)
    }

    pub(super) fn command(parent: &File, id: &str) -> io::Result<(Self, File)> {
        Self::claim(parent, id, true)
    }

    fn claim(parent: &File, id: &str, command: bool) -> io::Result<(Self, File)> {
        if !super::policy::valid_name(id, b"") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(windows)]
        crate::windows::private(parent)?;
        let directory = parent.try_clone()?;
        let partial = format!("{id}.partial");
        let suffix = if command { "command" } else { "transcript" };
        let complete = format!("{id}.{suffix}");
        let file = if command {
            fs::create_dir(parent, &partial)?
        } else {
            create_file(parent, &partial)?
        };
        // Claim first so a concurrent finalization cannot slip past the check.
        match fs::entry(parent, &complete) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            other => {
                drop(file);
                fs::remove(parent, &partial, command)?;
                other?;
                return Err(io::ErrorKind::AlreadyExists.into());
            }
        }
        Ok((
            Self {
                directory,
                partial,
                complete,
                id: fs::identity(&file)?,
            },
            file,
        ))
    }

    pub(super) fn finish(&self, file: File) -> io::Result<()> {
        sync_close(file, &self.directory, &self.partial)
    }

    pub(super) fn publish(self) -> io::Result<()> {
        if fs::entry(&self.directory, &self.partial)? != self.id {
            return Err(io::Error::other("recording entry changed"));
        }
        fs::publish(&self.directory, &self.partial, &self.complete)
    }
}

pub(super) fn sync_close(mut file: File, directory: &File, name: &str) -> io::Result<()> {
    if !cfg!(windows) || !file.metadata()?.is_dir() {
        file.flush()?;
        file.sync_all()?;
    }
    let id = fs::identity(&file)?;
    fs::close(file)?;
    if fs::entry(directory, name)? != id {
        return Err(io::Error::other("recording entry changed"));
    }
    Ok(())
}
