//! A complete `<id>.command` directory contains two independently grantable
//! raw files. Neither file in `<id>.partial` is evidence of completion.

use super::transcript::{self, Artifact, Output, Sink, create_file, sync_close};
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat};
use std::fs::File;
use std::io::{self, Write};

pub(super) struct Recorder(transcript::Recorder);

impl Recorder {
    pub(super) async fn open(directory: &File, id: &str) -> io::Result<Self> {
        transcript::Recorder::open_with(directory, id, Streams::create)
            .await
            .map(Self)
    }

    pub(super) fn sink(&self) -> Sink {
        self.0.sink()
    }

    pub(super) async fn failed(&mut self) {
        self.0.failed().await
    }

    pub(super) async fn finish(self, drained: bool) -> io::Result<()> {
        self.0.finish(drained).await
    }
}

struct Streams {
    directory: File,
    stdout: File,
    stderr: File,
}

impl Streams {
    fn create(parent: &File, id: &str) -> io::Result<(Artifact, Self)> {
        let (target, directory) =
            Artifact::claim(parent, id, "command", AtFlags::REMOVEDIR, |parent, name| {
                mkdirat(parent, name, Mode::RWXU)?;
                Ok(openat(
                    parent,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?
                .into())
            })?;
        let stdout = create_file(&directory, "stdout")?;
        let stderr = create_file(&directory, "stderr")?;
        Ok((
            target,
            Self {
                directory,
                stdout,
                stderr,
            },
        ))
    }
}

impl Output for Streams {
    fn record(&mut self, _: u64, channel: u8, bytes: &[u8]) -> io::Result<()> {
        match channel {
            2 => self.stdout.write_all(bytes),
            3 => self.stderr.write_all(bytes),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    fn finish(self) -> io::Result<File> {
        let stdout = sync_close(self.stdout, &self.directory, "stdout");
        let stderr = sync_close(self.stderr, &self.directory, "stderr");
        stdout.and(stderr)?;
        Ok(self.directory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::time::Duration;

    fn logs() -> (tempfile::TempDir, File) {
        let dir = tempfile::tempdir_in(".").unwrap();
        let pin = File::open(dir.path()).unwrap();
        (dir, pin)
    }

    #[tokio::test]
    async fn publishes_both_private_streams_verbatim_beyond_queue_capacity() {
        let (dir, pin) = logs();
        let partial = dir.path().join("build.partial");
        let complete = dir.path().join("build.command");
        let recorder = Recorder::open(&pin, "build").await.unwrap();
        assert_eq!(partial.metadata().unwrap().mode() & 0o777, 0o700);
        for name in ["stdout", "stderr"] {
            assert_eq!(partial.join(name).metadata().unwrap().mode() & 0o777, 0o600);
        }
        assert!(Recorder::open(&pin, "build").await.is_err());
        let sink = recorder.sink();
        let mut expected = Vec::new();
        for i in 0..64 {
            let bytes = [i; 8192];
            sink.reserve().await.unwrap().record(2, &bytes);
            sink.reserve().await.unwrap().record(3, &[0xff, i, 0]);
            expected.extend_from_slice(&bytes);
        }
        sink.reserve().await.unwrap().record(2, b"\xff\0last");
        assert!(!complete.exists());
        recorder.finish(true).await.unwrap();
        assert!(!partial.exists());
        expected.extend_from_slice(b"\xff\0last");
        assert_eq!(fs::read(complete.join("stdout")).unwrap(), expected);
        assert_eq!(
            fs::read(complete.join("stderr")).unwrap(),
            (0..64).flat_map(|i| [0xff, i, 0]).collect::<Vec<_>>()
        );
        assert!(Recorder::open(&pin, "build").await.is_err());
        assert!(!partial.exists());
    }

    #[tokio::test]
    async fn write_failure_wakes_peer_and_leaves_both_files_partial() {
        let (dir, pin) = logs();
        let mut recorder = Recorder(
            transcript::Recorder::open_with(&pin, "broken", |parent, id| {
                let (target, mut streams) = Streams::create(parent, id)?;
                streams.stderr = streams.directory.try_clone()?; // Read-only descriptor.
                Ok((target, streams))
            })
            .await
            .unwrap(),
        );
        let sink = recorder.sink();
        sink.reserve().await.unwrap().record(2, b"saved");
        sink.reserve().await.unwrap().record(3, b"lost");
        tokio::time::timeout(Duration::from_secs(1), recorder.failed())
            .await
            .unwrap();
        assert!(recorder.finish(true).await.is_err());
        assert!(!dir.path().join("broken.command").exists());
        assert_eq!(
            fs::read(dir.path().join("broken.partial/stdout")).unwrap(),
            b"saved"
        );
    }

    #[tokio::test]
    async fn refuses_links_swapped_files_and_late_collisions() {
        let (dir, pin) = logs();
        symlink("missing", dir.path().join("a.partial")).unwrap();
        symlink("missing", dir.path().join("b.command")).unwrap();
        for id in ["../escape", "a", "b"] {
            assert!(Recorder::open(&pin, id).await.is_err());
        }
        let recorder = Recorder::open(&pin, "swap").await.unwrap();
        let path = dir.path().join("swap.partial/stderr");
        fs::remove_file(&path).unwrap();
        symlink("stdout", path).unwrap();
        assert!(recorder.finish(true).await.is_err());
        assert!(!dir.path().join("swap.command").exists());
        let recorder = Recorder::open(&pin, "late").await.unwrap();
        fs::create_dir(dir.path().join("late.command")).unwrap();
        assert!(recorder.finish(true).await.is_err());
        assert!(dir.path().join("late.partial").exists());
    }
}
