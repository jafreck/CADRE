use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::VecDeque;

pub const CHUNK: usize = 32 * 1024;
pub const ADMISSION_BYTES: usize = 16 * LIMIT;
const STALL: Duration = Duration::from_secs(5);

#[cfg(unix)]
struct Output(tokio::io::unix::AsyncFd<io::Stdout>);

#[cfg(unix)]
impl Output {
    fn new() -> io::Result<Self> {
        use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
        use tokio::io::{Interest, unix::AsyncFd};

        let stdout = io::stdout();
        fcntl_setfl(&stdout, fcntl_getfl(&stdout)? | OFlags::NONBLOCK)?;
        // SAFETY: serve owns stdout for its lifetime and never replaces its fd.
        Ok(Self(unsafe {
            AsyncFd::register_with_interest(stdout, Interest::WRITABLE)?
        }))
    }

    async fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .async_io(tokio::io::Interest::WRITABLE, |out| {
                Ok(rustix::io::write(out, bytes)?)
            })
            .await
    }
}

#[cfg(windows)]
use blocking::Output;

// Windows children inherit synchronous pipes. Neither the scheduler nor
// Tokio shutdown can wait for a peer that has stopped reading.
#[cfg(any(windows, test))]
mod blocking {
    use std::io::{self, Write};
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    type WriteRequest = (Vec<u8>, oneshot::Sender<io::Result<usize>>);

    pub(super) struct Output {
        sender: mpsc::SyncSender<WriteRequest>,
        pending: Option<oneshot::Receiver<io::Result<usize>>>,
    }

    impl Output {
        #[cfg(windows)]
        pub(super) fn new() -> io::Result<Self> {
            use std::os::windows::io::AsHandle;
            // Do not hold Rust's stdout lock across a potentially stalled write.
            let handle = io::stdout().as_handle().try_clone_to_owned()?;
            Self::start(std::fs::File::from(handle))
        }

        fn start(mut writer: impl Write + Send + 'static) -> io::Result<Self> {
            let (sender, requests) = mpsc::sync_channel::<WriteRequest>(1);
            std::thread::Builder::new().spawn(move || {
                for (bytes, reply) in requests {
                    if reply.send(writer.write(&bytes)).is_err() {
                        break;
                    }
                }
            })?;
            Ok(Self {
                sender,
                pending: None,
            })
        }

        pub(super) async fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            // A different select! branch can win while the write is in flight.
            // Resume waiting for its result rather than sending the frame twice.
            if self.pending.is_none() {
                let (reply, result) = oneshot::channel();
                self.sender
                    .try_send((bytes.to_vec(), reply))
                    .map_err(|_| io::Error::other("stdout writer unavailable"))?;
                self.pending = Some(result);
            }
            let result = self.pending.as_mut().unwrap().await;
            self.pending = None;
            result.map_err(io::Error::other)?
        }
    }

    #[cfg(test)]
    #[tokio::test]
    async fn interrupted_poll_does_not_duplicate_a_pipe_write() {
        struct GatedWriter(mpsc::Receiver<usize>);
        impl Write for GatedWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.0.recv().map_err(io::Error::other)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (allow, gate) = mpsc::channel();
        let mut output = Output::start(GatedWriter(gate)).unwrap();
        tokio::select! {
            biased;
            _ = output.write(b"frame") => panic!("writer did not block"),
            () = std::future::ready(()) => {}
        }
        allow.send(2).unwrap();
        drop(allow);
        assert_eq!(output.write(b"frame").await.unwrap(), 2);
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Chunk {
    Chunk {
        transfer: u32,
        offset: usize,
        total: usize,
        base64: String,
    },
}

// Hosts serialize requests in ID order. Never reserve a peer-provided length.
#[derive(Default)]
pub struct RequestBuffer {
    bytes: Vec<u8>,
    identity: Option<(u32, usize)>,
}

impl RequestBuffer {
    pub fn incomplete(&self) -> bool {
        self.identity.is_some()
    }

    pub fn accept(
        &mut self,
        line: Vec<u8>,
        limit: usize,
    ) -> io::Result<Option<(Option<u32>, Vec<u8>)>> {
        let Ok(Chunk::Chunk {
            transfer,
            offset,
            total,
            base64,
        }) = serde_json::from_slice(&line)
        else {
            if self.identity.is_some() {
                return Err(io::Error::other("interrupted request transfer"));
            }
            return Ok(Some((None, line)));
        };
        let bytes = STANDARD.decode(base64).map_err(io::Error::other)?;
        if total > limit
            || total < LIMIT
            || offset >= total
            || offset != self.bytes.len()
            || bytes.len() != CHUNK.min(total - offset)
            || *self.identity.get_or_insert((transfer, total)) != (transfer, total)
        {
            return Err(io::Error::other("invalid request transfer"));
        }
        self.bytes.extend_from_slice(&bytes);
        Ok((self.bytes.len() == total).then(|| {
            self.identity = None;
            (Some(transfer), std::mem::take(&mut self.bytes))
        }))
    }
}

struct Delivery {
    transfer: u32,
    offset: usize,
    data: Vec<u8>,
}

struct Stream {
    handle: Option<u32>,
    messages: VecDeque<Delivery>,
}

pub struct Outbox {
    stdout: Output,
    streams: VecDeque<Stream>,
    frame: Vec<u8>,
    sent: usize,
    deadline: Instant,
    transfer: u32,
    bytes: usize,
    pub limit: usize,
}

impl Outbox {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            stdout: Output::new()?,
            streams: VecDeque::new(),
            frame: vec![],
            sent: 0,
            deadline: Instant::now(),
            transfer: 0,
            bytes: 0,
            limit: LIMIT,
        })
    }

    pub fn configure(&mut self, result: usize) -> bool {
        if result == 0 || result > (u32::MAX as usize - LIMIT) / 6 {
            return false;
        }
        // Even a text result made entirely of JSON escapes must fit.
        self.limit = (6 * result).max(4 * CAPTURE) + LIMIT;
        true
    }

    pub fn congested(&self) -> bool {
        self.bytes >= ADMISSION_BYTES || self.streams.len() >= 1024
    }

    pub fn can_read(&self) -> bool {
        self.bytes < self.limit + 2 * ADMISSION_BYTES && self.streams.len() < 2048
    }

    pub fn pending(&self) -> bool {
        !self.frame.is_empty() || !self.streams.is_empty()
    }

    pub fn enqueue(&mut self, replies: Vec<Reply>) -> io::Result<()> {
        for reply in replies {
            let handle = match &reply {
                Reply::Event { handle_id, .. } => Some(*handle_id),
                _ => None,
            };
            self.push(handle, reply)?;
        }
        Ok(())
    }

    pub fn push(&mut self, handle: Option<u32>, reply: Reply) -> io::Result<()> {
        let data = serde_json::to_vec(&reply)?;
        if data.len() > self.limit {
            return Err(io::Error::other("logical reply exceeds budget"));
        }
        if !self.pending() {
            self.deadline = Instant::now() + STALL;
        }
        self.bytes += data.len();
        self.transfer = self.transfer.wrapping_add(1);
        let message = Delivery {
            transfer: self.transfer,
            offset: 0,
            data,
        };
        if handle.is_some()
            && let Some(s) = self.streams.iter_mut().find(|s| s.handle == handle)
        {
            s.messages.push_back(message);
        } else {
            self.streams.push_back(Stream {
                // Ordinary single-frame events retain FIFO order. Once a
                // bulk transfer starts, queue successors until it drains.
                handle: handle.filter(|_| message.data.len() >= LIMIT),
                messages: [message].into(),
            });
        }
        Ok(())
    }

    // One frame per stream per round. No other message on the same handle
    // can overtake its predecessor, including a terminal event.
    fn frame(&mut self) -> io::Result<()> {
        let mut stream = self.streams.pop_front().unwrap();
        let item = stream.messages.front_mut().unwrap();
        let total = item.data.len();
        if total < LIMIT {
            self.frame = std::mem::take(&mut item.data);
            item.offset = total;
        } else {
            let end = (item.offset + CHUNK).min(total);
            self.frame = serde_json::to_vec(&Chunk::Chunk {
                transfer: item.transfer,
                offset: item.offset,
                total,
                base64: STANDARD.encode(&item.data[item.offset..end]),
            })?;
            item.offset = end;
        }
        if item.offset == total {
            self.bytes -= total;
            stream.messages.pop_front();
        }
        if !stream.messages.is_empty() {
            self.streams.push_back(stream);
        }
        self.frame.push(b'\n');
        self.sent = 0;
        Ok(())
    }

    pub async fn progress(&mut self) -> io::Result<()> {
        if self.frame.is_empty() {
            self.frame()?;
        }
        let write = self.stdout.write(&self.frame[self.sent..]);
        let n = tokio::time::timeout_at(self.deadline.into(), write)
            .await
            .map_err(|_| io::Error::other("stdout stalled"))??;
        if n == 0 {
            return Err(io::Error::other("stdout closed"));
        }
        self.sent += n;
        self.deadline = Instant::now() + STALL;
        if self.sent == self.frame.len() {
            self.frame.clear();
        }
        Ok(())
    }
}
