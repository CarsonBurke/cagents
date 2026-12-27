//! Reads from another computer on connections that earlier reads left open.
//!
//! A connection to a device answers its first question only after three round
//! trips, for its stream, its handshake and its authentication, so a read on a
//! connection of its own takes four and one on a kept connection takes one.
//! What this keeps are ordinary connections that have asked nothing but reads
//! and had their answers, for the next read to go on with.

use super::Operation;
use crate::{
    agent_execution::Authority,
    control::{ControlClient, ControlError},
    process::clock::since_boot,
    terminal_ipc::ProtocolErrorCode,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// How many connections are kept: as many as the reads a pane or a refresh
/// makes at once. Each holds a stream and two threads of the device's daemon.
const KEPT: usize = 4;

/// How long a connection waits for its next read. Someone going from one
/// channel to the next is back sooner. After a sleep or a lost network, one
/// that waited is slower to give up than a new one is to make.
const IDLE: Duration = Duration::from_secs(30);

static CONNECTIONS: Kept = Kept::new(IDLE);

/// Finished connections, which close once they have waited `idle`.
pub(super) struct Kept {
    idle: Duration,
    waiting: Mutex<Waiting>,
}

struct Waiting {
    /// The latest last.
    connections: VecDeque<Finished>,
    /// Whether a thread is there to close them.
    closing: bool,
}

struct Finished {
    /// The bridge's. One that takes over from another has a path of its own.
    socket: PathBuf,
    client: ControlClient,
    /// When it was left, on a clock that counts the computer's sleep.
    since: Duration,
}

impl Waiting {
    fn close_idle(&mut self, idle: Duration, now: Duration) {
        while self
            .connections
            .front()
            .is_some_and(|oldest| now.saturating_sub(oldest.since) >= idle)
        {
            self.connections.pop_front();
        }
    }
}

impl Kept {
    pub(super) const fn new(idle: Duration) -> Self {
        Self {
            idle,
            waiting: Mutex::new(Waiting {
                connections: VecDeque::new(),
                closing: false,
            }),
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.waiting().connections.len()
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The connection to `socket` that was used last, if its daemon still
    /// holds it open and has said nothing on it. Any that isn't so is closed.
    fn take(&self, socket: &Path) -> Option<ControlClient> {
        let now = since_boot().ok()?;
        let mut waiting = self.waiting();
        // The thread that closes them sleeps through the computer's sleep.
        waiting.close_idle(self.idle, now);
        waiting
            .connections
            .retain(|left| left.socket == socket && left.client.is_quiet());
        waiting.connections.pop_back().map(|left| left.client)
    }

    fn keep(&'static self, socket: PathBuf, client: ControlClient) {
        let Ok(since) = since_boot() else {
            return;
        };
        let mut waiting = self.waiting();
        waiting.connections.push_back(Finished {
            socket,
            client,
            since,
        });
        if waiting.connections.len() > KEPT {
            waiting.connections.pop_front();
        }
        if !waiting.closing {
            waiting.closing = std::thread::Builder::new()
                .name("device-reads".into())
                .spawn(|| self.close_when_idle())
                .is_ok();
            if !waiting.closing {
                waiting.connections.clear();
            }
        }
    }

    /// Closes each connection as its time is up, until none is left.
    fn close_when_idle(&self) {
        loop {
            let left = {
                let mut waiting = self.waiting();
                let now = since_boot().unwrap_or(Duration::MAX);
                waiting.close_idle(self.idle, now);
                let Some(oldest) = waiting.connections.front() else {
                    waiting.closing = false;
                    return;
                };
                self.idle.saturating_sub(now.saturating_sub(oldest.since))
            };
            std::thread::sleep(left);
        }
    }
}

/// Whether asking `operation` twice does no more than asking it once, which is
/// what a read on a kept connection may come to. What this can't tell is
/// asked once.
pub(super) fn repeats(operation: &Operation) -> bool {
    use crate::repository::RepositoryRequest;
    match operation {
        Operation::Repository(request) => serde_json::from_str::<RepositoryRequest>(request)
            .is_ok_and(|request| request.only_reads()),
        operation => crate::control::device_reads(operation),
    }
}

/// A connection for reads, kept for later ones when dropped after an answer.
pub(super) struct Reader {
    /// Taken only as the reader drops.
    client: Option<ControlClient>,
    /// Where the connection goes when it is done with, unless it is to close.
    home: Option<Home>,
    /// Whether an earlier read left it, and it hasn't answered since. It can
    /// have ended without anyone noticing.
    unproven: bool,
    /// Whether the last thing asked was answered.
    answered: bool,
}

struct Home {
    kept: &'static Kept,
    socket: PathBuf,
}

impl Reader {
    /// A reader whose connection closes with it.
    pub(super) fn once(client: ControlClient) -> Self {
        Self {
            client: Some(client),
            home: None,
            unproven: false,
            answered: false,
        }
    }

    /// A reader on the selected device's kept connection, or else on what
    /// `connect` makes. This computer's own daemon answers a new connection
    /// at once, and a session's authority stays with the connection that
    /// proved it, so neither is kept.
    pub(super) fn open<E>(
        authority: &Authority,
        connect: impl FnOnce() -> Result<ControlClient, E>,
    ) -> Result<Self, E> {
        let socket = (crate::device::is_remote() && authority.token().is_none())
            .then(|| crate::terminal::ipc::daemon_socket_path().ok())
            .flatten();
        match socket {
            Some(socket) => Self::open_kept(&CONNECTIONS, socket, connect),
            // Connecting says what is wrong with the socket.
            None => connect().map(Self::once),
        }
    }

    /// [`Self::open`] for an operation that [`repeats`], and a connection of
    /// its own for any other.
    pub(super) fn for_operation<E>(
        repeats: bool,
        authority: &Authority,
        connect: impl FnOnce() -> Result<ControlClient, E>,
    ) -> Result<Self, E> {
        if repeats {
            Self::open(authority, connect)
        } else {
            connect().map(Self::once)
        }
    }

    pub(super) fn open_kept<E>(
        kept: &'static Kept,
        socket: PathBuf,
        connect: impl FnOnce() -> Result<ControlClient, E>,
    ) -> Result<Self, E> {
        let left = kept.take(&socket);
        let unproven = left.is_some();
        let client = left.map_or_else(connect, Ok)?;
        Ok(Self {
            client: Some(client),
            home: Some(Home { kept, socket }),
            unproven,
            answered: false,
        })
    }

    fn client(&mut self) -> &mut ControlClient {
        self.client
            .as_mut()
            .expect("a reader has its connection until it drops")
    }

    pub(super) fn protocol(&self) -> u16 {
        self.client
            .as_ref()
            .expect("a reader has its connection until it drops")
            .protocol()
    }

    /// Asks `operation` through `ask`. Unless it [`repeats`], it is never
    /// asked on a connection another read left, nor leaves its own.
    pub(super) fn operation<T>(
        &mut self,
        operation: Operation,
        repeats: bool,
        mut ask: impl FnMut(&mut ControlClient, Operation) -> Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        if self.home.is_none() || !repeats {
            if self.unproven {
                self.reconnect()?;
            }
            self.home = None;
            return ask(self.client(), operation);
        }
        self.read(|client| ask(client, operation.clone()))
    }

    /// Reads through `ask`, which only reads, and again on a new connection where the kept one
    /// had ended.
    pub(super) fn read<T>(
        &mut self,
        mut ask: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        self.answered = false;
        let mut result = ask(self.client());
        if self.unproven
            && result
                .as_ref()
                .is_err_and(ControlError::is_connection_closed)
        {
            self.reconnect()?;
            result = ask(self.client());
        }
        self.unproven = false;
        self.answered = match &result {
            Ok(_) => true,
            // How the daemon says that the read itself failed.
            Err(ControlError::Remote { code, .. }) => *code == ProtocolErrorCode::InvalidRequest,
            Err(_) => false,
        };
        result
    }

    /// Goes on with a new connection to the same daemon. What the caller
    /// asks next was chosen for the protocol it knows.
    fn reconnect(&mut self) -> Result<(), ControlError> {
        let Some(home) = &self.home else {
            return Err(ControlError::ConnectionClosed);
        };
        let protocol = self.protocol();
        let mut client = ControlClient::connect(&home.socket)?;
        if client.protocol() != protocol {
            return Err(ControlError::ConnectionClosed);
        }
        client.authenticate(Authority::default())?;
        self.client = Some(client);
        self.unproven = false;
        Ok(())
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if self.answered
            && let Some(home) = self.home.take()
            && let Some(client) = self.client.take()
        {
            home.kept.keep(home.socket, client);
        }
    }
}
