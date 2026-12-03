//! Drive an already admitted mux connection on one Tokio task.
//!
//! The owner supplies the initial logical streams after negotiation. Each
//! lane gets its own mailbox, and returning a consumed chunk sends credit.
//! Dropping the last lane ends the connection. A reconnect establishes new
//! streams and can reuse the receive budget while old chunks are held.

use std::{
    collections::BTreeMap,
    io::{self, Read},
};

use thiserror::Error;
use tokio::{
    net::UnixStream,
    sync::{mpsc, oneshot},
};

use super::{
    CHUNK_OVERHEAD, Chunk, Codec, Flow, FlowError, ReceiveBudget, Received, StreamId, Traffic,
};
use crate::terminal::ipc::FrameError;

const PENDING_COMMANDS: usize = 32;

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("the daemon multiplex socket closed")]
    Disconnected,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error(transparent)]
    Flow(#[from] FlowError),
    #[error("the multiplex lane mailbox exceeded its credit bound")]
    MailboxFull,
}

#[derive(Debug, Error)]
pub enum LaneError {
    #[error("the daemon multiplex driver closed")]
    Closed,
    #[error(transparent)]
    Flow(#[from] FlowError),
}

pub enum LaneEvent {
    Data(Chunk),
    Finished,
    Cancelled,
}

pub struct Lane {
    id: StreamId,
    traffic: Traffic,
    commands: mpsc::Sender<Command>,
    mailbox: mpsc::Receiver<LaneEvent>,
}

impl Lane {
    /// Queue one chunk if the lane has credit and queue capacity. An accepted
    /// chunk can be sent even if the caller stops awaiting its status.
    pub async fn queue(&self, bytes: &[u8]) -> Result<(), LaneError> {
        if bytes.is_empty() || bytes.len() > self.traffic.max_chunk_bytes() {
            return Err(FlowError::ChunkSize.into());
        }
        self.apply(|| Operation::Queue(bytes.to_vec())).await
    }

    pub async fn finish(&self) -> Result<(), LaneError> {
        self.apply(|| Operation::Finish).await
    }

    /// Queue cancellation of both directions. Already accepted requests
    /// keep their own outcomes.
    pub async fn cancel(self) -> Result<(), LaneError> {
        self.apply(|| Operation::Cancel).await
    }

    pub async fn receive(&mut self) -> Option<LaneEvent> {
        self.mailbox.recv().await
    }

    pub async fn consumed(&self, chunk: Chunk) -> Result<(), LaneError> {
        self.commands
            .send(Command::Consumed(chunk))
            .await
            .map_err(|_| LaneError::Closed)
    }

    async fn apply(&self, operation: impl FnOnce() -> Operation) -> Result<(), LaneError> {
        let slot = self
            .commands
            .reserve()
            .await
            .map_err(|_| LaneError::Closed)?;
        let (completed, result) = oneshot::channel();
        slot.send(Command::Apply {
            id: self.id,
            operation: operation(),
            completed,
        });
        result.await.map_err(|_| LaneError::Closed)??;
        Ok(())
    }
}

enum Operation {
    Queue(Vec<u8>),
    Finish,
    Cancel,
}

enum Command {
    Apply {
        id: StreamId,
        operation: Operation,
        completed: oneshot::Sender<Result<(), FlowError>>,
    },
    Consumed(Chunk),
}

pub struct Driver {
    socket: UnixStream,
    flow: Flow,
    commands: mpsc::Receiver<Command>,
    mailboxes: BTreeMap<StreamId, mpsc::Sender<LaneEvent>>,
}

impl Driver {
    pub fn new(
        socket: UnixStream,
        budget: ReceiveBudget,
        admitted: impl IntoIterator<Item = (StreamId, Traffic)>,
    ) -> Result<(Self, BTreeMap<StreamId, Lane>), FlowError> {
        let mut flow = Flow::with_receive_budget(budget);
        let (sender, commands) = mpsc::channel(PENDING_COMMANDS);
        let mut mailboxes = BTreeMap::new();
        let mut lanes = BTreeMap::new();
        for (id, traffic) in admitted {
            flow.register(id, traffic)?;
            // Even one-byte chunks spend framing credit. Reserve enough
            // slots for that maximum plus a terminal event.
            let capacity = traffic.window() as usize / (CHUNK_OVERHEAD + 1) + 1;
            let (events, mailbox) = mpsc::channel(capacity);
            mailboxes.insert(id, events);
            lanes.insert(
                id,
                Lane {
                    id,
                    traffic,
                    commands: sender.clone(),
                    mailbox,
                },
            );
        }
        Ok((
            Self {
                socket,
                flow,
                commands,
                mailboxes,
            },
            lanes,
        ))
    }

    pub async fn run(mut self) -> Result<(), DriverError> {
        let mut reader = Codec::default();
        let mut writer = Codec::default();
        let mut wire = Vec::new();
        let mut written = 0;
        loop {
            let want_write = written < wire.len() || self.flow.has_pending_frames();
            tokio::select! {
                command = self.commands.recv() => {
                    let Some(command) = command else { return Ok(()); };
                    self.apply(command);
                }
                readiness = self.socket.readable() => {
                    readiness?;
                    match reader.read(&mut SocketReader(&self.socket)) {
                        Ok(Some(frame)) => {
                            let received = self.flow.receive(frame)?;
                            self.deliver(received)?;
                        }
                        Ok(None) => return Err(DriverError::Disconnected),
                        Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                readiness = self.socket.writable(), if want_write => {
                    readiness?;
                    if written == wire.len() {
                        wire.clear();
                        written = 0;
                        let frame = self.flow.next_frame().expect("queued multiplex frame");
                        writer.write(&mut wire, &frame)?;
                    }
                    match self.socket.try_write(&wire[written..]) {
                        Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                        Ok(count) => written += count,
                        Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
    }

    fn apply(&mut self, command: Command) {
        match command {
            Command::Apply {
                id,
                operation,
                completed,
            } => {
                let result = match operation {
                    Operation::Queue(bytes) => self.flow.queue_data(id, &bytes),
                    Operation::Finish => self.flow.finish(id),
                    Operation::Cancel => {
                        self.mailboxes.remove(&id);
                        self.flow.cancel(id)
                    }
                };
                let _ = completed.send(result);
            }
            Command::Consumed(chunk) => self.flow.consumed(chunk),
        }
    }

    fn deliver(&mut self, received: Received) -> Result<(), DriverError> {
        let (id, event, ends) = match received {
            Received::Data(chunk) => (chunk.stream(), LaneEvent::Data(chunk), false),
            Received::Finished(id) => (id, LaneEvent::Finished, true),
            Received::Cancelled(id) => (id, LaneEvent::Cancelled, true),
            Received::Transport => return Ok(()),
        };
        let Some(mailbox) = self.mailboxes.get(&id) else {
            return Ok(());
        };
        match mailbox.try_send(event) {
            Ok(()) if ends => {
                self.mailboxes.remove(&id);
            }
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.mailboxes.remove(&id);
                match self.flow.cancel(id) {
                    Ok(()) | Err(FlowError::UnknownStream) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Err(mpsc::error::TrySendError::Full(_)) => return Err(DriverError::MailboxFull),
        }
        Ok(())
    }
}

struct SocketReader<'a>(&'a UnixStream);

impl Read for SocketReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(bytes)
    }
}

#[cfg(test)]
mod tests;
