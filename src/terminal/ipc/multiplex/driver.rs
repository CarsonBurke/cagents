//! Drive an already admitted mux connection on one Tokio task.
//!
//! The owner supplies the initial logical streams after negotiation. Each
//! lane gets its own mailbox and returns credit as consumers drop chunks.
//! Dropping a lane cancels it. Dropping the last lane ends the connection.
//! A reconnect can reuse the receive budget while old chunks are held.

use std::{
    collections::BTreeMap,
    io::{self, Read},
    sync::Arc,
};

use thiserror::Error;
use tokio::{
    net::UnixStream,
    sync::{Notify, mpsc, oneshot},
};

use super::{
    CHUNK_OVERHEAD, Chunk, Codec, Flow, FlowError, Frame, ReceiveBudget, Received, StreamId,
    Traffic,
};
use crate::terminal::ipc::FrameError;

const PENDING_COMMANDS: usize = 32;
const CREDITS_PER_WRITE: usize = 32;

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
    Data(LaneChunk),
    Finished,
    Cancelled,
}

/// Owns a charged receive buffer. Dropping it returns credit even when
/// its consumer is cancelled or the command queue is full.
pub struct LaneChunk {
    chunk: Option<Chunk>,
    returned: mpsc::UnboundedSender<Chunk>,
}

impl LaneChunk {
    pub fn bytes(&self) -> &[u8] {
        self.chunk.as_ref().unwrap().bytes()
    }
}

impl Drop for LaneChunk {
    fn drop(&mut self) {
        let _ = self.returned.send(self.chunk.take().unwrap());
    }
}

pub struct Lane {
    id: StreamId,
    traffic: Traffic,
    epoch: Arc<()>,
    commands: mpsc::Sender<Command>,
    mailbox: mpsc::Receiver<LaneEvent>,
    cancellation: Option<mpsc::UnboundedSender<Cancellation>>,
}

impl Lane {
    /// Queue one chunk if the lane has credit and queue capacity. An accepted
    /// chunk can be sent even if the caller stops awaiting its status.
    pub async fn queue(&self, bytes: &[u8]) -> Result<(), LaneError> {
        if bytes.is_empty() || bytes.len() > self.traffic.max_chunk_bytes() {
            return Err(FlowError::ChunkSize.into());
        }
        self.apply(|| Operation::Queue {
            bytes: bytes.to_vec(),
            wake: None,
        })
        .await
    }

    pub async fn finish(&self) -> Result<(), LaneError> {
        self.apply(|| Operation::Finish(None)).await
    }

    pub(super) fn traffic(&self) -> Traffic {
        self.traffic
    }

    pub(super) fn epoch(&self) -> &Arc<()> {
        &self.epoch
    }

    pub(super) async fn queue_wait(
        &mut self,
        bytes: &[u8],
        wake: &Arc<Notify>,
    ) -> Result<(), LaneError> {
        loop {
            let result = self
                .apply(|| Operation::Queue {
                    bytes: bytes.to_vec(),
                    wake: Some(Arc::clone(wake)),
                })
                .await;
            match result {
                Err(LaneError::Flow(FlowError::WouldBlock)) => {
                    tokio::select! {
                        () = wake.notified() => {}
                        () = self.commands.closed() => return Err(LaneError::Closed),
                    }
                }
                result => return result,
            }
        }
    }

    pub(super) async fn finish_flushed(&mut self) -> Result<(), LaneError> {
        let (finished, completion) = oneshot::channel();
        self.apply(|| Operation::Finish(Some(finished))).await?;
        completion.await.map_err(|_| LaneError::Closed)
    }

    /// Queue cancellation of both directions and wait for local admission.
    /// Already accepted requests keep their own outcomes. Closing the last
    /// lane can end the physical connection before the peer sees Cancel.
    pub async fn cancel(mut self) -> Result<(), LaneError> {
        let (completed, result) = oneshot::channel();
        self.request_cancel(Some(completed))?;
        result.await.map_err(|_| LaneError::Closed)
    }

    pub async fn receive(&mut self) -> Option<LaneEvent> {
        self.mailbox.recv().await
    }

    fn request_cancel(&mut self, completed: Option<oneshot::Sender<()>>) -> Result<(), LaneError> {
        if let Some(sender) = self.cancellation.take() {
            sender
                .send(Cancellation {
                    id: self.id,
                    completed,
                })
                .map_err(|_| LaneError::Closed)?;
        }
        Ok(())
    }

    async fn apply(&self, operation: impl FnOnce() -> Operation) -> Result<(), LaneError> {
        let slot = self
            .commands
            .reserve()
            .await
            .map_err(|_| LaneError::Closed)?;
        let (completed, result) = oneshot::channel();
        slot.send(Command {
            id: self.id,
            operation: operation(),
            completed,
        });
        result.await.map_err(|_| LaneError::Closed)??;
        Ok(())
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        let _ = self.request_cancel(None);
    }
}

enum Operation {
    Queue {
        bytes: Vec<u8>,
        wake: Option<Arc<Notify>>,
    },
    Finish(Option<oneshot::Sender<()>>),
}

struct Command {
    id: StreamId,
    operation: Operation,
    completed: oneshot::Sender<Result<(), FlowError>>,
}

struct Cancellation {
    id: StreamId,
    completed: Option<oneshot::Sender<()>>,
}

pub struct Driver {
    socket: UnixStream,
    flow: Flow,
    commands: mpsc::Receiver<Command>,
    mailboxes: BTreeMap<StreamId, mpsc::Sender<LaneEvent>>,
    cancellations: mpsc::UnboundedReceiver<Cancellation>,
    return_credit: mpsc::UnboundedSender<Chunk>,
    returned_credits: mpsc::UnboundedReceiver<Chunk>,
    waiting: BTreeMap<StreamId, (usize, Arc<Notify>)>,
    finishing: BTreeMap<StreamId, oneshot::Sender<()>>,
}

impl Driver {
    pub fn new(
        socket: UnixStream,
        budget: ReceiveBudget,
        admitted: impl IntoIterator<Item = (StreamId, Traffic)>,
    ) -> Result<(Self, BTreeMap<StreamId, Lane>), FlowError> {
        let mut flow = Flow::with_receive_budget(budget);
        for (id, traffic) in admitted {
            flow.register(id, traffic)?;
        }
        Ok(Self::from_admitted_flow(socket, flow))
    }

    pub(super) fn from_admitted_flow(
        socket: UnixStream,
        flow: Flow,
    ) -> (Self, BTreeMap<StreamId, Lane>) {
        let epoch = Arc::new(());
        let (sender, commands) = mpsc::channel(PENDING_COMMANDS);
        // A non-cloneable Lane can enqueue one cancellation, and a returned
        // chunk keeps its receive reservation until the driver consumes it.
        let (cancel, cancellations) = mpsc::unbounded_channel();
        let (return_credit, returned_credits) = mpsc::unbounded_channel();
        let mut mailboxes = BTreeMap::new();
        let mut lanes = BTreeMap::new();
        for (&id, lane) in &flow.streams {
            let traffic = lane.traffic;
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
                    epoch: Arc::clone(&epoch),
                    commands: sender.clone(),
                    mailbox,
                    cancellation: Some(cancel.clone()),
                },
            );
        }
        (
            Self {
                socket,
                flow,
                commands,
                mailboxes,
                cancellations,
                return_credit,
                returned_credits,
                waiting: BTreeMap::new(),
                finishing: BTreeMap::new(),
            },
            lanes,
        )
    }

    pub async fn run(mut self) -> Result<(), DriverError> {
        let mut reader = Codec::default();
        let mut writer = Codec::default();
        let mut outbound = Outbound::default();
        loop {
            let want_write = outbound.pending() || self.flow.has_pending_frames();
            tokio::select! {
                Some(cancellation) = self.cancellations.recv() => {
                    self.cancel(cancellation, &mut outbound)?;
                }
                Some(chunk) = self.returned_credits.recv() => {
                    self.flow.consumed(chunk);
                }
                command = self.commands.recv() => {
                    let Some(command) = command else { return Ok(()); };
                    self.cancel_waiting(&mut outbound)?;
                    self.apply(command);
                }
                readiness = self.socket.readable() => {
                    readiness?;
                    match reader.read(&mut SocketReader(&self.socket)) {
                        Ok(Some(frame)) => {
                            let may_unblock = matches!(&frame, Frame::Credit { .. } | Frame::Cancel { .. });
                            let received = self.flow.receive(frame)?;
                            self.deliver(received, &mut outbound)?;
                            if may_unblock {
                                self.wake_writers();
                            }
                        }
                        Ok(None) => return Err(DriverError::Disconnected),
                        Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                readiness = self.socket.writable(), if want_write => {
                    readiness?;
                    self.cancel_waiting(&mut outbound)?;
                    if !outbound.pending() {
                        // Let returned credits enter the Flow scheduler before
                        // picking another frame, with a bound on read-side work.
                        for _ in 0..CREDITS_PER_WRITE {
                            let Ok(chunk) = self.returned_credits.try_recv() else { break; };
                            self.flow.consumed(chunk);
                        }
                        let Some(frame) = self.flow.next_frame() else { continue; };
                        if matches!(&frame, Frame::Data { .. }) {
                            self.wake_writers();
                        }
                        outbound.stage(frame, &mut writer)?;
                    }
                    outbound.write(&self.socket)?;
                    if !outbound.pending()
                        && let Some(id) = outbound.finished_lane.take()
                        && let Some(finished) = self.finishing.remove(&id)
                    {
                        let _ = finished.send(());
                    }
                }
            }
        }
    }

    fn apply(&mut self, command: Command) {
        let Command {
            id,
            operation,
            completed,
        } = command;
        let result = match operation {
            Operation::Queue { bytes, wake } => {
                let result = self.flow.queue_data(id, &bytes);
                if matches!(result, Err(FlowError::WouldBlock))
                    && let Some(wake) = wake
                {
                    self.waiting.insert(id, (bytes.len(), wake));
                }
                result
            }
            Operation::Finish(flushed) => self.flow.finish(id).map(|()| {
                if let Some(flushed) = flushed {
                    self.finishing.insert(id, flushed);
                }
            }),
        };
        let _ = completed.send(result);
    }

    fn wake_writers(&mut self) {
        let flow = &self.flow;
        self.waiting.retain(|id, (length, wake)| {
            if matches!(flow.check_send(*id, *length), Err(FlowError::WouldBlock)) {
                true
            } else {
                wake.notify_one();
                false
            }
        });
    }

    fn cancel_waiting(&mut self, outbound: &mut Outbound) -> Result<(), FlowError> {
        // There is at most one notice per admitted lane. Apply them before
        // handling old commands or starting another wire frame.
        while let Ok(cancellation) = self.cancellations.try_recv() {
            self.cancel(cancellation, outbound)?;
        }
        Ok(())
    }

    fn cancel(
        &mut self,
        cancellation: Cancellation,
        outbound: &mut Outbound,
    ) -> Result<(), FlowError> {
        self.retire_lane(cancellation.id, outbound)?;
        if let Some(completed) = cancellation.completed {
            let _ = completed.send(());
        }
        Ok(())
    }

    fn retire_lane(&mut self, id: StreamId, outbound: &mut Outbound) -> Result<(), FlowError> {
        self.mailboxes.remove(&id);
        self.finishing.remove(&id);
        outbound.discard_data(id);
        if let Err(error) = self.flow.cancel(id)
            && error != FlowError::UnknownStream
        {
            return Err(error);
        }
        self.wake_writers();
        Ok(())
    }

    fn deliver(&mut self, received: Received, outbound: &mut Outbound) -> Result<(), DriverError> {
        let (id, event, ends) = match received {
            Received::Data(chunk) => (
                chunk.stream(),
                LaneEvent::Data(LaneChunk {
                    chunk: Some(chunk),
                    returned: self.return_credit.clone(),
                }),
                false,
            ),
            Received::Finished(id) => (id, LaneEvent::Finished, true),
            Received::Cancelled(id) => {
                self.finishing.remove(&id);
                outbound.discard_data(id);
                (id, LaneEvent::Cancelled, true)
            }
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
                self.retire_lane(id, outbound)?;
            }
            Err(mpsc::error::TrySendError::Full(_)) => return Err(DriverError::MailboxFull),
        }
        Ok(())
    }
}

#[derive(Default)]
struct Outbound {
    wire: Vec<u8>,
    written: usize,
    data_lane: Option<StreamId>,
    finished_lane: Option<StreamId>,
}

impl Outbound {
    fn pending(&self) -> bool {
        self.written < self.wire.len()
    }

    fn stage(&mut self, frame: Frame, writer: &mut Codec) -> Result<(), FrameError> {
        self.wire.clear();
        self.written = 0;
        self.data_lane = match &frame {
            Frame::Data { stream, .. } => Some(*stream),
            _ => None,
        };
        self.finished_lane = match &frame {
            Frame::Finish { stream } => Some(*stream),
            _ => None,
        };
        writer.write(&mut self.wire, &frame)
    }

    fn discard_data(&mut self, id: StreamId) {
        if self.written == 0 && self.data_lane == Some(id) {
            self.wire.clear();
            self.data_lane = None;
        }
    }

    fn write(&mut self, socket: &UnixStream) -> io::Result<()> {
        match socket.try_write(&self.wire[self.written..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => self.written += count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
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
