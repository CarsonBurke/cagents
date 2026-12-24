use std::cell::{Cell, RefCell};
use std::io::{Error, ErrorKind, Read, Result};
use std::os::unix::io::AsRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use sctk::data_device_manager::ReadPipe;
use sctk::reexports::calloop::timer::{TimeoutAction, Timer};
use sctk::reexports::calloop::{LoopHandle, PostAction, RegistrationToken};

use crate::mime::MimeType;
use crate::state::set_non_blocking;

/// How long a transfer may take to start, and then go without sending anything.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a transfer that keeps sending may take. An image its owner encodes
/// as it sends it can take a while.
pub(crate) const MAX_TRANSFER_TIME: Duration = Duration::from_secs(30);
pub(crate) const MAX_READ_BYTES: usize = 32 * 1024 * 1024;
const MAX_PENDING_READS: usize = 4;

type ReadResult = Result<(Vec<u8>, MimeType)>;
type Callback = Box<dyn FnOnce(ReadResult) + Send>;

/// Holds a slot from submission through completion, including requests still in
/// the queue.
pub struct ReadReply {
    callback: Option<Callback>,
    pending_reads: Arc<AtomicUsize>,
}

impl ReadReply {
    pub(crate) fn new(
        pending_reads: &Arc<AtomicUsize>,
        callback: impl FnOnce(ReadResult) + Send + 'static,
    ) -> Option<Self> {
        if pending_reads
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < MAX_PENDING_READS).then_some(n + 1)
            })
            .is_err()
        {
            callback(Err(Error::new(ErrorKind::WouldBlock, "too many clipboard reads pending")));
            return None;
        }

        Some(Self { callback: Some(Box::new(callback)), pending_reads: pending_reads.clone() })
    }

    pub(crate) fn send(mut self, result: ReadResult) {
        let callback = self.callback.take().expect("clipboard reply has already been sent");
        drop(self);
        callback(result);
    }
}

impl Drop for ReadReply {
    fn drop(&mut self) {
        self.pending_reads.fetch_sub(1, Ordering::Relaxed);
        if let Some(callback) = self.callback.take() {
            callback(Err(worker_stopped()));
        }
    }
}

pub(crate) fn worker_stopped() -> Error {
    Error::new(ErrorKind::BrokenPipe, "clipboard worker stopped")
}

pub(crate) fn timed_out() -> Error {
    Error::new(ErrorKind::TimedOut, "clipboard transfer timed out")
}

struct Completion {
    reply: RefCell<Option<ReadReply>>,
    /// When the transfer fails unless more arrives first.
    deadline: Cell<Instant>,
    timer: Cell<Option<RegistrationToken>>,
}

impl Completion {
    fn send(&self, result: ReadResult) {
        let reply = self.reply.borrow_mut().take();
        if let Some(reply) = reply {
            reply.send(result);
        }
    }
}

pub(crate) fn register<Data: 'static>(
    handle: &LoopHandle<'static, Data>,
    pipe: ReadPipe,
    mut mime: MimeType,
    idle: Duration,
    longest: Duration,
    max_bytes: usize,
    reply: ReadReply,
) {
    if let Err(err) = unsafe { set_non_blocking(pipe.as_raw_fd()) } {
        reply.send(Err(err));
        return;
    }

    let started = Instant::now();
    let end = started + longest;
    let deadline = (started + idle).min(end);
    let completion = Rc::new(Completion {
        reply: RefCell::new(Some(reply)),
        deadline: Cell::new(deadline),
        timer: Cell::new(None),
    });
    let pipe_completion = completion.clone();
    let pipe_handle = handle.downgrade();
    let mut buffer = ReadBuffer { contents: Vec::new(), max_bytes };
    let pipe_token = handle.insert_source(pipe, move |_, file, _| {
        // ReadPipe is level-triggered. A single chunk per dispatch gives the other
        // sources a turn even when the selection owner keeps writing.
        let file = unsafe { file.get_mut() };
        let received = buffer.contents.len();
        match buffer.read(file, pipe_completion.deadline.get()) {
            Poll::Pending => {
                if buffer.contents.len() > received {
                    pipe_completion.deadline.set((Instant::now() + idle).min(end));
                }
                PostAction::Continue
            },
            Poll::Ready(result) => {
                if let (Some(handle), Some(timer)) =
                    (pipe_handle.upgrade(), pipe_completion.timer.get())
                {
                    handle.remove(timer);
                }
                pipe_completion.send(result.map(|contents| (contents, std::mem::take(&mut mime))));
                PostAction::Remove
            },
        }
    });
    let pipe_token = match pipe_token {
        Ok(token) => token,
        Err(err) => {
            completion.send(Err(err.error.into()));
            return;
        },
    };

    let timer_completion = completion.clone();
    let timer_handle = handle.downgrade();
    let timer = handle.insert_source(Timer::from_deadline(deadline), move |_, _, _| {
        // More arrived since the timer was set.
        let deadline = timer_completion.deadline.get();
        if Instant::now() < deadline {
            return TimeoutAction::ToInstant(deadline);
        }
        if let Some(handle) = timer_handle.upgrade() {
            handle.remove(pipe_token);
        }
        timer_completion.send(Err(timed_out()));
        TimeoutAction::Drop
    });
    match timer {
        Ok(token) => completion.timer.set(Some(token)),
        Err(err) => {
            handle.remove(pipe_token);
            completion.send(Err(err.error.into()));
        },
    }
}

struct ReadBuffer {
    contents: Vec<u8>,
    max_bytes: usize,
}

impl ReadBuffer {
    fn read(&mut self, source: &mut impl Read, deadline: Instant) -> Poll<Result<Vec<u8>>> {
        if Instant::now() >= deadline {
            return Poll::Ready(Err(timed_out()));
        }

        let mut chunk = [0; 16 * 1024];
        let remaining = self.max_bytes - self.contents.len();
        // One byte past the limit distinguishes an oversized transfer from EOF at the
        // limit.
        let read_len = chunk.len().min(remaining + 1);
        match source.read(&mut chunk[..read_len]) {
            Ok(0) => Poll::Ready(Ok(std::mem::take(&mut self.contents))),
            Ok(n) if n > remaining => Poll::Ready(Err(Error::new(
                ErrorKind::InvalidData,
                "clipboard data exceeds the size limit",
            ))),
            Ok(n) => {
                let length = self.contents.len() + n;
                if length > self.contents.capacity() {
                    let capacity = length.next_power_of_two().min(self.max_bytes);
                    self.contents
                        .try_reserve_exact(capacity - self.contents.len())
                        .map_err(|error| Error::new(ErrorKind::OutOfMemory, error))?;
                }
                self.contents.extend_from_slice(&chunk[..n]);
                Poll::Pending
            },
            Err(err) if matches!(err.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                Poll::Pending
            },
            Err(err) => Poll::Ready(Err(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::io::Write;
    use std::os::unix::io::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{self, Receiver, TryRecvError};

    use sctk::reexports::calloop::EventLoop;

    use super::*;

    #[test]
    fn stalled_read_times_out_closes_pipe_and_leaves_other_reads_working() {
        let mut fixture = Fixture::new();
        let (mut stalled_writer, stalled) = fixture.start(32, Duration::from_millis(200));
        stalled_writer.write_all(b"unfinished").unwrap();

        let (mut writer, ready) = fixture.start(32, READ_TIMEOUT);
        writer.write_all(b"second selection").unwrap();
        drop(writer);

        let (bytes, mime) = fixture.wait(&ready).unwrap();
        assert_eq!(bytes, b"second selection");
        assert_eq!(mime, MimeType::from(Cow::Borrowed("text/plain")));
        assert_eq!(fixture.wait(&stalled).unwrap_err().kind(), ErrorKind::TimedOut);
        assert_eq!(
            stalled_writer.write_all(b"too late").unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn a_transfer_lasts_as_long_as_it_keeps_sending_up_to_a_limit() {
        let idle = Duration::from_millis(400);
        let mut fixture = Fixture::new();
        let (mut writer, reply) = fixture.start(32, idle);
        let (mut endless, stopped) = fixture.start_for(32, idle, Duration::from_millis(700));
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(1000) {
            writer.write_all(b"a").unwrap();
            // Refused once its time is over.
            let _ = endless.write_all(b"a");
            fixture.event_loop.dispatch(Duration::from_millis(100), &mut ()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(stopped.try_recv().unwrap().unwrap_err().kind(), ErrorKind::TimedOut);
        drop(writer);
        assert!(!fixture.wait(&reply).unwrap().0.is_empty());
    }

    #[test]
    fn transfer_at_the_size_limit_succeeds() {
        let mut fixture = Fixture::new();
        let (mut writer, reply) = fixture.start(4, READ_TIMEOUT);
        writer.write_all(b"1234").unwrap();
        drop(writer);

        assert_eq!(fixture.wait(&reply).unwrap().0, b"1234");
    }

    #[test]
    fn oversized_transfer_is_rejected_before_the_writer_closes() {
        let mut fixture = Fixture::new();
        let (mut writer, reply) = fixture.start(4, READ_TIMEOUT);
        writer.write_all(b"12345").unwrap();

        assert_eq!(fixture.wait(&reply).unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(writer.write_all(b"too late").unwrap_err().kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn pending_reads_are_bounded_and_shutdown_resolves_each_request() {
        let fixture = Fixture::new();
        let pending = fixture.pending.clone();
        let reads: Vec<_> =
            (0..MAX_PENDING_READS).map(|_| fixture.start(4, READ_TIMEOUT)).collect();
        let (_writer, rejected) = fixture.start(4, READ_TIMEOUT);
        assert_eq!(rejected.try_recv().unwrap().unwrap_err().kind(), ErrorKind::WouldBlock);

        drop(fixture);
        for (_, reply) in reads {
            assert_eq!(reply.try_recv().unwrap().unwrap_err().kind(), ErrorKind::BrokenPipe);
        }
        assert_eq!(pending.load(Ordering::Relaxed), 0);
    }

    struct Fixture {
        event_loop: EventLoop<'static, ()>,
        pending: Arc<AtomicUsize>,
    }

    impl Fixture {
        fn new() -> Self {
            Self { event_loop: EventLoop::try_new().unwrap(), pending: Arc::default() }
        }

        fn start(&self, max_bytes: usize, idle: Duration) -> (UnixStream, Receiver<ReadResult>) {
            self.start_for(max_bytes, idle, MAX_TRANSFER_TIME)
        }

        fn start_for(
            &self,
            max_bytes: usize,
            idle: Duration,
            longest: Duration,
        ) -> (UnixStream, Receiver<ReadResult>) {
            let (reader, writer) = UnixStream::pair().unwrap();
            let (sender, receiver) = mpsc::channel();
            if let Some(reply) = ReadReply::new(&self.pending, move |result| {
                let _ = sender.send(result);
            }) {
                register(
                    &self.event_loop.handle(),
                    ReadPipe::from(OwnedFd::from(reader)),
                    MimeType::from(Cow::Borrowed("text/plain")),
                    idle,
                    longest,
                    max_bytes,
                    reply,
                );
            }
            (writer, receiver)
        }

        fn wait(&mut self, receiver: &Receiver<ReadResult>) -> ReadResult {
            let deadline = Instant::now() + READ_TIMEOUT + Duration::from_secs(1);
            loop {
                match receiver.try_recv() {
                    Ok(result) => {
                        assert_eq!(receiver.try_recv().unwrap_err(), TryRecvError::Disconnected);
                        return result;
                    },
                    Err(TryRecvError::Empty) => (),
                    Err(error) => panic!("clipboard callback disconnected: {error}"),
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "clipboard callback did not finish");
                self.event_loop.dispatch(remaining, &mut ()).unwrap();
            }
        }
    }
}
