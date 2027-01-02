//! Private binary log: `CADRE\x01`, then (u64 sequence from zero, u8 channel,
//! u16 length, payload). Integers are big-endian. Only `.transcript` is complete.

use super::{SettlementError, storage::Artifact};
use std::fs::File;
use std::io::{self, Write};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, timeout_at};

const STALL: Duration = Duration::from_secs(2);
const SLOTS: usize = 32;
const CHUNK: usize = 8192;

enum Work {
    Record(u8, Vec<u8>),
    Finish,
}

#[derive(Clone)]
pub(super) struct Sink {
    queue: mpsc::Sender<Work>,
    deadline: watch::Sender<Option<Instant>>,
}

pub(super) struct Permit<'a> {
    slot: mpsc::Permit<'a, Work>,
    deadline: &'a watch::Sender<Option<Instant>>,
}

impl Permit<'_> {
    // Consume immediately after successful pipe I/O, without an intervening await.
    pub(super) fn record(self, channel: u8, bytes: &[u8]) {
        assert!((1..=3).contains(&channel) && bytes.len() <= CHUNK);
        let record = Work::Record(channel, bytes.to_vec());
        // Serialize the idle -> busy transition with the writer's empty check.
        self.deadline.send_if_modified(|deadline| {
            self.slot.send(record);
            let idle = deadline.is_none();
            deadline.get_or_insert_with(|| Instant::now() + STALL);
            idle
        });
    }
}

impl Sink {
    fn channel() -> (Self, mpsc::Receiver<Work>) {
        let (queue, pending) = mpsc::channel(SLOTS);
        let (deadline, _) = watch::channel(Some(Instant::now() + STALL));
        (Self { queue, deadline }, pending)
    }

    pub(super) async fn reserve(&self) -> Result<Permit<'_>, &'static str> {
        tokio::select! {
            biased;
            () = self.stalled() => Err("RECORDING_FAILED"),
            slot = self.queue.reserve() => slot.map(|slot| Permit { slot, deadline: &self.deadline })
                .map_err(|_| "RECORDING_FAILED"),
        }
    }

    async fn stalled(&self) {
        let mut clock = self.deadline.subscribe();
        loop {
            let deadline = *clock.borrow_and_update();
            match deadline {
                Some(end) if Instant::now() >= end => return,
                Some(end) => {
                    let _ = timeout_at(end, clock.changed()).await;
                }
                None => {
                    let _ = clock.changed().await;
                }
            }
        }
    }
}

pub(super) struct Recorder {
    sink: Sink,
    done: oneshot::Receiver<io::Result<Artifact>>,
}

impl Recorder {
    pub(super) async fn open(directory: &File, id: &str) -> io::Result<Self> {
        Self::open_with(directory, id, Artifact::create).await
    }

    pub(super) async fn open_with<W: Output>(
        directory: &File,
        id: &str,
        create: fn(&File, &str) -> io::Result<(Artifact, W)>,
    ) -> io::Result<Self> {
        let directory = directory.try_clone()?;
        let id = id.to_owned();
        let (opened, ready) = oneshot::channel();
        // Even opening the file can stall. Tokio waits for its blocking pool
        // during shutdown, so use the same independent writer for setup.
        std::thread::Builder::new().spawn(move || {
            let (target, output) = match create(&directory, &id) {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = opened.send(Err(error));
                    return;
                }
            };
            let (sink, pending) = Sink::channel();
            let deadline = sink.deadline.clone();
            let (reply, done) = oneshot::channel();
            if opened.send(Ok(Self { sink, done })).is_ok() {
                let _ = reply.send(write_log(output, pending, deadline, target));
            }
        })?;
        tokio::time::timeout(STALL, ready)
            .await?
            .map_err(io::Error::other)?
    }

    pub(super) fn sink(&self) -> Sink {
        self.sink.clone()
    }

    pub(super) async fn failed(&mut self) {
        tokio::select! {
            () = self.sink.queue.closed() => (),
            () = self.sink.stalled() => (),
        }
    }

    pub(super) async fn finish(self, saved: bool) -> Result<(), SettlementError> {
        if !saved {
            // A failed reservation means the writer either exited or stalled.
            // Preserve its I/O error if it exited, but never publish a partial stream.
            let error = if self.sink.queue.is_closed() {
                match tokio::time::timeout(STALL, self.done).await {
                    Ok(Ok(Err(error))) => error,
                    Ok(_) => io::ErrorKind::BrokenPipe.into(),
                    Err(error) => error.into(),
                }
            } else {
                io::ErrorKind::TimedOut.into()
            };
            return Err(SettlementError::new("recordStream", &error));
        }
        let target = self
            .finalize()
            .await
            .map_err(|error| SettlementError::new("finishRecording", &error))?;
        // Only this final poll can publish. Dropping the future while sync or
        // close is blocked leaves no background task authorized to rename.
        target
            .publish()
            .map_err(|error| SettlementError::new("publishRecording", &error))
    }

    async fn finalize(self) -> io::Result<Artifact> {
        let end = Instant::now() + STALL;
        let target = timeout_at(end, async {
            let _ = self.sink.queue.send(Work::Finish).await;
            self.done.await.map_err(io::Error::other)?
        })
        .await??;
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(target)
    }
}

pub(super) trait Output: 'static {
    fn start(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn record(&mut self, sequence: u64, channel: u8, bytes: &[u8]) -> io::Result<()>;
    /// Return the partial file or directory to sync, close and publish.
    fn finish(self) -> io::Result<File>;
}

impl Output for File {
    fn start(&mut self) -> io::Result<()> {
        self.write_all(b"CADRE\x01")
    }

    fn record(&mut self, sequence: u64, channel: u8, bytes: &[u8]) -> io::Result<()> {
        let mut header = [0; 11];
        header[..8].copy_from_slice(&sequence.to_be_bytes());
        header[8] = channel;
        header[9..].copy_from_slice(&(bytes.len() as u16).to_be_bytes());
        self.write_all(&header)?;
        self.write_all(bytes)
    }

    fn finish(self) -> io::Result<File> {
        Ok(self)
    }
}

fn write_log(
    mut output: impl Output,
    mut pending: mpsc::Receiver<Work>,
    deadline: watch::Sender<Option<Instant>>,
    target: Artifact,
) -> io::Result<Artifact> {
    output.start()?;
    let mut sequence = 0_u64;
    loop {
        if !deadline.send_if_modified(|end| {
            let now = Instant::now();
            if end.is_some_and(|end| now >= end) {
                return false;
            }
            *end = (!pending.is_empty()).then_some(now + STALL);
            true
        }) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match pending.blocking_recv() {
            Some(Work::Record(channel, bytes)) => {
                output.record(sequence, channel, &bytes)?;
                sequence += 1;
            }
            Some(Work::Finish) => break,
            None => return Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
    target.finish(output.finish()?)?;
    Ok(target)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};
    use tokio::time::timeout;

    fn logs() -> (tempfile::TempDir, File) {
        let dir = tempfile::tempdir_in(".").unwrap();
        let pin = File::open(dir.path()).unwrap();
        (dir, pin)
    }

    #[tokio::test]
    async fn private_binary_log_outlives_queue_capacity() {
        let (dir, pin) = logs();
        let recorder = Recorder::open(&pin, "run_1").await.unwrap();
        let sink = recorder.sink();
        let partial = dir.path().join("run_1.partial");
        assert_eq!(partial.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(Recorder::open(&pin, "run_1").await.is_err());
        let mut expected = b"CADRE\x01".to_vec();
        for i in 0..(2 * SLOTS) {
            let channel = (1 + i % 3) as u8;
            let payload = [i as u8 ^ 0xff; CHUNK];
            sink.reserve().await.unwrap().record(channel, &payload);
            expected.extend_from_slice(&(i as u64).to_be_bytes());
            expected.push(channel);
            expected.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            expected.extend_from_slice(&payload);
        }
        recorder.finish(true).await.unwrap();
        assert!(!partial.exists());
        assert_eq!(
            fs::read(dir.path().join("run_1.transcript")).unwrap(),
            expected
        );
        assert!(Recorder::open(&pin, "run_1").await.is_err());
        assert!(!partial.exists());
    }

    #[tokio::test]
    async fn rejects_unsafe_ids_links_and_late_collisions() {
        let (dir, pin) = logs();
        for id in ["", "..", "../x", "x/y", "x\0y", &"x".repeat(129)] {
            assert!(Recorder::open(&pin, id).await.is_err());
        }
        symlink("missing", dir.path().join("a.partial")).unwrap();
        symlink("missing", dir.path().join("b.transcript")).unwrap();
        assert!(Recorder::open(&pin, "a").await.is_err());
        assert!(Recorder::open(&pin, "b").await.is_err());
        let recorder = Recorder::open(&pin, "late").await.unwrap();
        let complete = dir.path().join("late.transcript");
        fs::write(&complete, b"original").unwrap();
        assert!(recorder.finish(true).await.is_err());
        assert_eq!(fs::read(complete).unwrap(), b"original");
        assert!(dir.path().join("late.partial").exists());
    }

    #[tokio::test]
    async fn write_error_notifies_idle_peer_and_prevents_commit() {
        let (dir, pin) = logs();
        let (target, _) = Artifact::create(&pin, "error").unwrap();
        let readonly = File::open(dir.path().join("error.partial")).unwrap();
        let (sink, pending) = Sink::channel();
        let (reply, done) = oneshot::channel();
        let error = write_log(readonly, pending, sink.deadline.clone(), target);
        assert!(error.is_err());
        let _ = reply.send(error);
        let mut recorder = Recorder { sink, done };
        timeout(Duration::from_secs(1), recorder.failed())
            .await
            .unwrap();
        assert!(recorder.finish(true).await.is_err());
        assert!(!dir.path().join("error.transcript").exists());
    }

    #[tokio::test]
    async fn stalled_writer_fails_even_if_peer_stops_sending() {
        let (sink, mut blocked) = Sink::channel();
        let (_reply, done) = oneshot::channel();
        let mut recorder = Recorder {
            sink: sink.clone(),
            done,
        };
        for _ in 0..SLOTS {
            sink.reserve().await.unwrap().record(3, &[0; CHUNK]);
        }
        assert!(sink.queue.try_reserve().is_err());
        sink.deadline
            .send_replace(Some(Instant::now() + Duration::from_millis(10)));
        timeout(Duration::from_secs(1), recorder.failed())
            .await
            .unwrap();
        assert!(sink.reserve().await.is_err());
        assert!(recorder.finish(false).await.is_err());
        let mut bytes = 0;
        while let Ok(Work::Record(_, data)) = blocked.try_recv() {
            bytes += data.len();
        }
        assert_eq!(bytes, SLOTS * CHUNK);
        println!("stalled transcript writer: {bytes} queued payload bytes");
    }

    #[tokio::test]
    async fn cancelling_finish_cannot_publish_a_late_success() {
        let (dir, pin) = logs();
        let (target, file) = Artifact::create(&pin, "cancel").unwrap();
        let (sink, pending) = Sink::channel();
        let deadline = sink.deadline.clone();
        let (reply, done) = oneshot::channel();
        let recorder = Recorder { sink, done };
        // Poll through enqueueing Finish, then cancel before the writer runs.
        tokio::select! {
            biased;
            _ = recorder.finish(true) => panic!("writer has not started"),
            () = std::future::ready(()) => (),
        }
        let late = std::thread::spawn(move || write_log(file, pending, deadline, target))
            .join()
            .unwrap();
        assert!(late.is_ok());
        assert!(reply.send(late).is_err());
        assert!(dir.path().join("cancel.partial").exists());
        assert!(!dir.path().join("cancel.transcript").exists());
    }
}
