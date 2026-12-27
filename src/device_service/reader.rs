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
    terminal_ipc::ProtocolErrorCode,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

/// How many connections are kept: as many as the reads a pane or a refresh
/// makes at once. Each holds a stream and two threads of the device's daemon.
const KEPT: usize = 4;

static CONNECTIONS: Kept = Kept(Mutex::new(VecDeque::new()));

/// Finished connections, the latest last, with the bridge socket each is on.
/// A bridge that takes over from another has a socket path of its own.
pub(super) struct Kept(Mutex<VecDeque<(PathBuf, ControlClient)>>);

impl Kept {
    #[cfg(test)]
    pub(super) const fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// The connection to `socket` that was used last, if its daemon still
    /// holds it open and has said nothing on it. Any that isn't so is closed.
    fn take(&self, socket: &Path) -> Option<ControlClient> {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|(on, client)| on == socket && client.is_quiet());
        kept.pop_back().map(|(_, client)| client)
    }

    fn keep(&self, socket: PathBuf, client: ControlClient) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.push_back((socket, client));
        if kept.len() > KEPT {
            kept.pop_front();
        }
    }
}

/// Whether asking `operation` twice does no more than asking it once, which is
/// what a read on a kept connection may come to.
pub(super) fn repeats(operation: &Operation) -> bool {
    use crate::repository::RepositoryRequest;
    match operation {
        Operation::Repository(request) => serde_json::from_str::<RepositoryRequest>(request)
            .is_ok_and(|request| {
                !request.mutates()
                    && !matches!(request, RepositoryRequest::CreatePullRequest { .. })
            }),
        // Everything asked of the histories reads them.
        Operation::ConversationHistory(_) => true,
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

    /// [`Self::open`] where `operation` may be asked on a kept connection.
    pub(super) fn for_operation<E>(
        operation: &Operation,
        authority: &Authority,
        connect: impl FnOnce() -> Result<ControlClient, E>,
    ) -> Result<Self, E> {
        if repeats(operation) {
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

    /// Asks `operation` through `ask`. One that does something is never asked
    /// on a connection another read left, nor leaves its own.
    pub(super) fn operation<T>(
        &mut self,
        operation: Operation,
        mut ask: impl FnMut(&mut ControlClient, Operation) -> Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        if self.home.is_none() || !repeats(&operation) {
            if self.unproven {
                self.reconnect()?;
            }
            self.home = None;
            return ask(self.client(), operation);
        }
        self.read(|client| ask(client, operation.clone()))
    }

    /// Reads through `ask`, and again on a new connection where the kept one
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
