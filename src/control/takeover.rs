//! What a client does when the daemon it talks to goes away and another takes
//! its place, as in an update or after a crash. It connects again, and asks
//! again whatever does no more when asked twice. Of anything else it says that
//! nobody knows whether it was done.

use super::*;
use crate::{
    agent_execution::Operation as Agent, device_service::Operation as Device,
    terminal_ipc::named::Asked,
};

/// How long a client looks for the daemon that takes over. After a second
/// crash in a row that daemon may be started only seconds later, and then has
/// to start.
pub const TAKEOVER: Duration = Duration::from_secs(15);

/// [`TAKEOVER`], except on the thread of a test that has to wait it out and
/// has shortened it with [`takeover_time::quick`].
pub fn takeover_time() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        takeover_time::current()
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        TAKEOVER
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod takeover_time {
    use std::{cell::Cell, time::Duration};

    /// Several of the first pauses, so that a search is still one.
    const QUICK: Duration = Duration::from_millis(600);

    thread_local! {
        static TIME: Cell<Duration> = const { Cell::new(super::TAKEOVER) };
    }

    pub(super) fn current() -> Duration {
        TIME.get()
    }

    /// Has clients on this thread give up sooner, until the guard drops.
    #[must_use = "the time is restored when the guard drops"]
    pub fn quick() -> impl Drop {
        struct Restore(Duration);
        impl Drop for Restore {
            fn drop(&mut self) {
                TIME.set(self.0);
            }
        }
        Restore(TIME.replace(QUICK))
    }
}

/// How many daemons in a row may go away over one request. One that ends
/// whichever daemon reads it must not go on to end the next.
const LOST_ANSWERS: usize = 3;

/// The pauses before each attempt to reach the daemon that takes over. It is
/// usually back at once, so the first are short; after [`TAKEOVER`] something
/// slower is under way, such as an update that closes chats first.
#[derive(Debug)]
pub struct Pauses {
    began: Instant,
    taken: usize,
}

impl Pauses {
    const FIRST: [Duration; 4] = [
        Duration::from_millis(25),
        Duration::from_millis(50),
        Duration::from_millis(100),
        Duration::from_millis(250),
    ];
    const LATER: Duration = Duration::from_millis(500);

    pub fn begin() -> Self {
        Self {
            began: Instant::now(),
            taken: 0,
        }
    }

    /// Sleeps before the next attempt, but not past `until`.
    pub fn pause(&mut self, until: Instant) {
        let pause = if self.began.elapsed() < TAKEOVER {
            Self::FIRST[self.taken.min(Self::FIRST.len() - 1)]
        } else {
            Self::LATER
        };
        self.taken += 1;
        thread::sleep(pause.min(until.saturating_duration_since(Instant::now())));
    }
}

/// How a connection finds the daemon that takes over from its own.
#[derive(Clone)]
pub struct Redial {
    socket: PathBuf,
    /// Whom the connection acts for, once its daemon was told.
    authority: Option<Authority>,
}

impl Redial {
    pub fn to(socket: &Path) -> Self {
        Self {
            socket: socket.to_owned(),
            authority: None,
        }
    }

    pub(super) fn act_for(&mut self, authority: Authority) {
        self.authority = Some(authority);
    }

    /// One attempt to reach the daemon that takes over, ending by `until`.
    pub fn connect(&self, until: Instant) -> Result<ControlClient, ControlError> {
        let mut client = connect_by(&self.socket, Some(until))?;
        if let Some(authority) = &self.authority {
            client.authenticate(authority.clone())?;
        }
        Ok(client)
    }
}

/// [`ControlClient::connect`], ending by `deadline` at the latest.
fn connect_by(socket: &Path, deadline: Option<Instant>) -> Result<ControlClient, ControlError> {
    let ordinary =
        Instant::now() + ControlClient::handshake_timeout(crate::device::is_bridge_socket(socket));
    let deadline = deadline.map_or(ordinary, |deadline| deadline.min(ordinary));
    ControlClient::connect_before(socket, deadline)
}

/// Whether the daemon that takes over may answer a later attempt.
fn may_pass(error: &ControlError) -> bool {
    error.is_daemon_changing() || is_timeout_error(error)
}

/// Whether a daemon may yet answer where this attempt failed.
fn may_yet_answer(socket: &Path, error: &ControlError) -> bool {
    let ControlError::Connect(error) = error else {
        // It took the connection, and went away or is about to. Or nobody took
        // it, and it waits for the next daemon.
        return error.is_daemon_changing() || is_timeout_error(error) && daemon_returns(socket);
    };
    if !matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) {
        return false;
    }
    daemon_is_coming(socket)
}

/// Whether a daemon is on its way to `socket`, or on its way out. The one that
/// holds the lease doesn't answer yet, or no more. An update may hold only its
/// own fence between the two. Where nobody holds either, none comes, whether
/// or not the last one left its socket behind.
pub(crate) fn daemon_is_coming(socket: &Path) -> bool {
    crate::daemon::HostLease::is_held_at(socket).unwrap_or(false)
        || crate::instance::daemon_launch_is_updating(socket).unwrap_or(false)
}

/// Whether the daemon at `socket` ended unasked and its supervisor is about to
/// start the next. Until then the supervisor keeps the listener and the lease,
/// so that a connection finds a place to wait, and nobody answers it.
pub fn daemon_returns(socket: &Path) -> bool {
    /// How the supervisor names its process while it stands in for a daemon.
    const SUPERVISOR: &[u8] = b"cagents-keeper";
    crate::daemon::locked_owner_pid_at(socket)
        .ok()
        .flatten()
        .and_then(|pid| fs::read(format!("/proc/{pid}/comm")).ok())
        .is_some_and(|name| name.trim_ascii_end() == SUPERVISOR)
}

impl ControlClient {
    /// Connects to the daemon that serves `socket`, or that is about to: while
    /// one takes over from another, this looks for up to [`TAKEOVER`], and no
    /// longer than `deadline`. It starts none. The connection it returns
    /// outlasts its daemon, as [`Self::outlasting`] has it.
    pub fn connect_through_takeover(
        socket: &Path,
        deadline: Option<Instant>,
    ) -> Result<Self, ControlError> {
        // A device's own bridge waits for its daemon.
        let bridged = crate::device::is_bridge_socket(socket);
        let mut pauses = Pauses::begin();
        let until = Instant::now() + takeover_time();
        let until = deadline.map_or(until, |deadline| deadline.min(until));
        loop {
            match connect_by(socket, deadline) {
                Err(error)
                    if !bridged && Instant::now() < until && may_yet_answer(socket, &error) =>
                {
                    pauses.pause(until);
                }
                Ok(client) => return Ok(client.outlasting(socket)),
                // It took the connection, but not what it was opened for.
                Err(error) if error.is_connection_closed() => {
                    return Err(ControlError::NotSent(Box::new(error)));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Has this connection outlast the daemon at `socket`. When that goes away
    /// without an answer, or refuses because it is stopping, the connection
    /// becomes one to the daemon that takes over, and asks it again what is
    /// safe to ask twice. A request that may have been carried out already
    /// fails as [`ControlError::Unacknowledged`].
    ///
    /// This ends once the connection watches or attaches to something, which
    /// another daemon knows nothing of.
    pub fn outlasting(mut self, socket: &Path) -> Self {
        self.redial = Some(Redial::to(socket));
        self
    }

    /// Runs `ask` for a caller that has its own way of asking again, as one
    /// that waits longer. This connection then repeats nothing by itself.
    pub fn repeated_by<T>(
        &mut self,
        socket: &Path,
        ask: impl FnOnce(&mut Self, &Redial) -> T,
    ) -> T {
        let outlasting = self.redial.take();
        let redial = outlasting.clone().unwrap_or_else(|| Redial::to(socket));
        let answer = ask(self, &redial);
        self.redial = outlasting;
        answer
    }

    /// Whether this connection holds nothing that only its own daemon knows.
    fn outlasts(&self) -> bool {
        self.redial.is_some() && self.attached_chats.is_empty() && self.terminal_streams.is_empty()
    }

    /// Sends a baseline request through `send`, as often as [`Self::outlasting`]
    /// allows.
    pub(super) fn ask(
        &mut self,
        request: ClientRequest,
        deadline: Option<Instant>,
        mut send: impl FnMut(&mut Self, ClientRequest) -> Result<ServerResponse, ControlError>,
    ) -> Result<ServerResponse, ControlError> {
        if !self.outlasts() {
            return send(self, request);
        }
        self.ask_as(asked(&request), deadline, |client| {
            send(client, request.clone())
        })
    }

    /// Asks through `send`, and again of the daemon that takes over where that
    /// does no more, or where nothing was done.
    pub(super) fn ask_as<T>(
        &mut self,
        asked: Asked,
        deadline: Option<Instant>,
        mut send: impl FnMut(&mut Self) -> Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        if !self.outlasts() {
            return send(self);
        }
        if asked == Asked::Here {
            self.redial = None;
            return send(self);
        }
        let mut search = None;
        let mut losses = 0;
        // What became of the request where a daemon had it and didn't answer.
        let mut unanswered = None;
        loop {
            let written = self.requests_written;
            let error = match send(self) {
                Err(error) if !error.is_daemon_changing() => return Err(error),
                Err(error) if self.requests_written == written => {
                    ControlError::NotSent(Box::new(error))
                }
                Err(error) => error,
                answered => return answered,
            };
            let lost = if error.is_turned_away() {
                error
            } else {
                // Of any other request nobody knows whether it was carried out.
                if asked == Asked::Once {
                    return Err(ControlError::Unacknowledged(Box::new(error)));
                }
                losses += 1;
                if losses == LOST_ANSWERS {
                    return Err(error);
                }
                unanswered = Some(error);
                ControlError::ConnectionClosed
            };
            let (pauses, until) = search.get_or_insert_with(|| {
                let until = Instant::now() + takeover_time();
                (
                    Pauses::begin(),
                    deadline.map_or(until, |deadline| deadline.min(until)),
                )
            });
            if let Err(error) = self.redial(pauses, *until, lost) {
                return Err(match unanswered {
                    // Why no other was reached says nothing about it.
                    Some(unanswered) if may_pass(&error) => unanswered,
                    None if error.may_have_been_carried_out() => {
                        ControlError::NotSent(Box::new(error))
                    }
                    _ => error,
                });
            }
        }
    }

    /// Becomes a connection to the daemon that takes over, or fails with why
    /// none was reached, which is `lost` at first.
    fn redial(
        &mut self,
        pauses: &mut Pauses,
        until: Instant,
        mut lost: ControlError,
    ) -> Result<(), ControlError> {
        let Some(redial) = self.redial.clone() else {
            return Err(lost);
        };
        loop {
            pauses.pause(until);
            if Instant::now() >= until {
                return Err(lost);
            }
            match redial.connect(until) {
                Ok(mut client) => {
                    client.attachment = self.attachment.take();
                    // Callers compare counts from before and after a request.
                    client.requests_written += self.requests_written;
                    client.redial = Some(redial);
                    *self = client;
                    return Ok(());
                }
                Err(error) if may_pass(&error) => lost = error,
                // No later attempt could speak to it either.
                Err(error) => return Err(error),
            }
        }
    }
}

/// What a baseline request is to the daemon that takes over. One that isn't
/// named here is taken to do something.
fn asked(request: &ClientRequest) -> Asked {
    use ClientRequest as Request;
    let reads = match request {
        Request::Connect { .. }
        | Request::Attach { .. }
        | Request::Detach { .. }
        | Request::Snapshot { .. }
        | Request::AcknowledgeRedraw { .. }
        | Request::ChatAttach { .. }
        | Request::ChatDetach { .. }
        | Request::ChatRead { .. }
        | Request::WatchTerminals
        | Request::WatchWorkspaceModel
        | Request::WatchNotifications { .. }
        | Request::NotificationPresence { .. }
        | Request::WatchWork
        | Request::WatchConversationPullRequests { .. }
        | Request::WatchMobile { .. }
        | Request::WatchDeviceStats
        | Request::RegisterMobileBridge(_)
        | Request::Shutdown
        | Request::ShutdownV1 { .. }
        | Request::PrepareUpgrade { .. }
        | Request::UpgradeImpact { .. }
        | Request::PrepareConfirmedUpgrade { .. }
        | Request::ResolveUpgradeChat { .. } => return Asked::Here,
        Request::List
        | Request::ListPage { .. }
        | Request::ListResidentTerminals
        | Request::ReadTerminalLineage { .. }
        | Request::ReadTerminalRemovalBasis { .. }
        | Request::ReadCapturedTerminalRemovalBasis { .. }
        | Request::ReadWorkspaceModel
        | Request::ReadWorkspaceSnapshot
        | Request::ReadWorkspaceMetadata { .. }
        | Request::ReadWorkspaceView { .. }
        | Request::ReadNotifications
        | Request::ReadMobileBridges { .. }
        | Request::ReadChatClose { .. }
        | Request::ChatList
        | Request::ChatListPage { .. }
        | Request::ChatPreview { .. }
        | Request::ChatCandidates { .. }
        | Request::ChatCapacityInspect
        | Request::ChatReleaseInspect { .. }
        | Request::ChatQueueRecipientScope { .. }
        | Request::ChatReadExitedQueue { .. }
        | Request::ChatReadExitedQueuePage { .. }
        | Request::ChatReadRetiredQueueAttestation { .. }
        | Request::VerifyChatTerminalHandoff { .. }
        | Request::SignDeviceChallenge { .. }
        | Request::Authenticate { .. }
        | Request::BuildInfo
        | Request::StartupState
        | Request::DaemonStatus
        | Request::ProviderStatus => true,
        Request::Agent { operation, .. } => agent_reads(operation),
        Request::Automation { operation, .. } => operation.only_reads(),
        Request::Command { operation, .. } => operation.only_reads(),
        Request::Candidates { request, .. } => request.only_reads(),
        Request::DeviceOperation { operation } => device_reads(operation),
        Request::DeviceTrust { request } => {
            matches!(request, crate::device_trust::Request::Links)
        }
        Request::Work(request) => {
            use crate::work::Request as Work;
            matches!(
                request,
                Work::Board { .. } | Work::RemovalPlan { .. } | Work::Snapshots { .. }
            )
        }
        Request::Browser(request) => {
            matches!(request, crate::browser_agent::Request::List)
        }
        _ => false,
    };
    Asked::reading(reads)
}

/// Whether asking an agent operation again does no more than the first time.
/// A submission repeats too, by its key, but the daemon that takes over may
/// be one that doesn't know it: its sender asks again itself.
fn agent_reads(operation: &Agent) -> bool {
    match operation {
        Agent::Status(_)
        | Agent::Run(_)
        | Agent::List
        | Agent::Directory(_)
        | Agent::AccountInfo(_)
        | Agent::Requests(_)
        | Agent::PeekInbox(_)
        | Agent::AcknowledgeInbox(_)
        | Agent::Transcript(_)
        | Agent::Members(_)
        | Agent::Sessions(_)
        | Agent::Context { .. }
        | Agent::Stopped(_)
        | Agent::CompactionStatus(_)
        | Agent::SessionsWithPlacement(_)
        | Agent::Submitted(_) => true,
        Agent::Console { command, .. } => {
            matches!(command, crate::agent_execution::ConsoleCommand::Read { .. })
        }
        _ => false,
    }
}

/// Whether `operation` changes nothing, so that asking it again does no more
/// than asking it once. Each is named, so that a new one has to be placed.
pub(crate) fn device_reads(operation: &Device) -> bool {
    use crate::device_service::GitOperation as Git;
    match operation {
        Device::Home
        | Device::ProjectNavigation { .. }
        | Device::AccountsRead
        | Device::Skills { .. }
        | Device::Discover { .. }
        | Device::List { .. }
        | Device::ListPage { .. }
        | Device::Read { .. }
        | Device::ReadImage { .. }
        | Device::ReadImageAsset { .. }
        | Device::ImageAssetSizes(_)
        | Device::ImageStamps { .. } => true,
        Device::Git { operation, .. } => match operation {
            Git::Status | Git::Worktrees | Git::Diff { .. } | Git::CheckWorktreeRemoval { .. } => {
                true
            }
            Git::CreateWorktree { .. }
            | Git::RemoveWorktree { .. }
            | Git::Stage { .. }
            | Git::Unstage { .. }
            | Git::Commit { .. }
            | Git::CreateWorktreeFromBranch { .. }
            | Git::CloseAndRemoveWorktree { .. }
            | Git::RecreateWorktree { .. } => false,
        },
        // What their text asks may be a change.
        Device::Repository(_) | Device::ConversationHistory(_) => false,
        Device::RemoveMergedWorktree { .. }
        | Device::AccountLifecycle { .. }
        | Device::AccountsCache { .. }
        | Device::AccountsUpdate { .. }
        | Device::AccountLogin { .. }
        | Device::AccountProbe { .. }
        | Device::Write { .. }
        | Device::AccountDefault { .. }
        | Device::AccountReset { .. }
        | Device::AccountProbeAfterLogin { .. }
        | Device::CloseSessions(_)
        | Device::AccountsRefresh
        | Device::StageImagePart(_)
        | Device::CloseTerminalProof(_)
        | Device::CloseTerminalRetained(_)
        | Device::StageFilePart(_)
        // The first part takes the snapshot the others are read from.
        | Device::ReadFilePart(_)
        | Device::RepositorySave(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_execution::Reply,
        terminal_ipc::{DAEMON_DRAINING, SOCKET_FILE_NAME},
    };

    /// What a daemon does with the next request of a connection.
    enum Then {
        Answer(Box<ServerMessage>),
        /// It says only that it leaves, and may still finish the request.
        LastWord,
        /// It reads the request and goes away.
        Leave,
        /// It goes away without having read one.
        HangUp,
    }

    fn answer(message: ServerMessage) -> Then {
        Then::Answer(Box::new(message))
    }

    fn accepted() -> Then {
        answer(ServerMessage::Response {
            response: ServerResponse::Accepted,
        })
    }

    fn listed() -> Then {
        answer(ServerMessage::Response {
            response: ServerResponse::Agent(Reply::Listed(Vec::new())),
        })
    }

    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("takeover"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        }
    }

    /// Serves one connection after another at `socket` and returns the
    /// requests it read. Each connection could be to another daemon. One with
    /// nothing to do gets the last word in place of a greeting.
    fn serve(socket: &Path, connections: Vec<Vec<Then>>) -> thread::JoinHandle<Vec<ClientRequest>> {
        let listener = crate::descriptor::bind(socket).unwrap();
        thread::spawn(move || {
            let mut asked = Vec::new();
            for connection in connections {
                let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
                let hello = if connection.is_empty() {
                    Then::LastWord
                } else {
                    answer(ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof(),
                            resumed: Vec::new(),
                        },
                    })
                };
                for (index, then) in std::iter::once(hello).chain(connection).enumerate() {
                    if matches!(then, Then::HangUp) {
                        break;
                    }
                    let envelope: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    if index > 0 {
                        asked.push(envelope.request);
                    }
                    let (request_id, message) = match then {
                        Then::Answer(message) => (Some(envelope.request_id), *message),
                        Then::LastWord => (None, ServerMessage::HostShuttingDown),
                        Then::Leave | Then::HangUp => break,
                    };
                    let last = request_id.is_none();
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id,
                            proof: proof(),
                            message,
                        },
                    )
                    .unwrap();
                    if last {
                        break;
                    }
                }
            }
            asked
        })
    }

    fn connect(socket: &Path) -> ControlClient {
        ControlClient::connect_through_takeover(socket, None).unwrap()
    }

    fn list(client: &mut ControlClient) -> Result<Reply, ControlError> {
        client.agent(Authority::default(), Agent::List)
    }

    fn change(client: &mut ControlClient) -> Result<ServerResponse, ControlError> {
        client.request_strict(ClientRequest::SendTestNotification)
    }

    #[test]
    fn a_read_goes_to_the_daemon_that_takes_over() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![Then::Leave], vec![listed()]]);
        let mut client = connect(&socket);
        assert_eq!(list(&mut client).unwrap(), Reply::Listed(Vec::new()));
        assert_eq!(client.requests_written, 2);
        drop(client);
        assert_eq!(daemons.join().unwrap().len(), 2);
    }

    #[test]
    fn a_change_whose_answer_was_lost_is_not_made_twice() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![Then::Leave], vec![listed()]]);
        let mut client = connect(&socket);
        let lost = change(&mut client).unwrap_err();
        assert!(matches!(lost, ControlError::Unacknowledged(_)), "{lost:?}");
        assert!(lost.may_have_been_carried_out());
        assert!(lost.is_daemon_changing());
        // What is asked next still finds the daemon that took over.
        list(&mut client).unwrap();
        drop(client);
        let asked = daemons.join().unwrap();
        assert!(
            matches!(
                asked[..],
                [
                    ClientRequest::SendTestNotification,
                    ClientRequest::Agent { .. }
                ]
            ),
            "{asked:?}"
        );
    }

    /// The connection had ended before the change could leave, so nobody needs
    /// to hear of it.
    #[test]
    fn a_change_that_never_left_goes_to_the_next_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![Then::HangUp], vec![accepted()]]);
        let mut client = connect(&socket);
        client.stream.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(matches!(change(&mut client), Ok(ServerResponse::Accepted)));
        drop(client);
        assert_eq!(daemons.join().unwrap().len(), 1);
    }

    #[test]
    fn a_change_that_reaches_no_daemon_is_said_not_to_have_been_made() {
        let _quick = takeover_time::quick();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![Then::HangUp]]);
        let mut client = connect(&socket);
        assert!(daemons.join().unwrap().is_empty());
        let unsent = change(&mut client).unwrap_err();
        assert!(!unsent.may_have_been_carried_out(), "{unsent:?}");
        assert!(!unsent.told().contains("os error"), "{unsent:?}");
    }

    #[test]
    fn a_change_a_stopping_daemon_turned_away_is_made_by_the_next() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let draining = ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            DAEMON_DRAINING,
            false,
        );
        let committed = ProtocolError::daemon_shutdown_committed();
        let daemons = serve(
            &socket,
            vec![
                vec![answer(ServerMessage::Error(draining))],
                vec![answer(ServerMessage::Error(committed))],
                vec![accepted()],
            ],
        );
        let mut client = connect(&socket);
        assert!(matches!(change(&mut client), Ok(ServerResponse::Accepted)));
        drop(client);
        assert_eq!(daemons.join().unwrap().len(), 3);
    }

    /// A daemon says that it leaves before it finishes what it has begun. So a
    /// change it hasn't answered may still be made, and only a read goes to
    /// the next daemon.
    #[test]
    fn a_last_word_is_no_proof_that_a_change_was_not_made() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(
            &socket,
            vec![
                // In place of a greeting: the next one is found although
                // nobody holds a lease that says it is coming.
                Vec::new(),
                vec![Then::LastWord],
                Vec::new(),
                vec![listed(), Then::LastWord],
            ],
        );
        let mut client = connect(&socket);
        list(&mut client).unwrap();
        let left = change(&mut client).unwrap_err();
        assert!(matches!(left, ControlError::Unacknowledged(_)), "{left:?}");
        assert!(left.may_have_been_carried_out());
        drop(client);
        let asked = daemons.join().unwrap();
        assert!(
            matches!(
                asked[..],
                [
                    ClientRequest::Agent { .. },
                    ClientRequest::Agent { .. },
                    ClientRequest::SendTestNotification,
                ]
            ),
            "{asked:?}"
        );
    }

    #[test]
    fn a_client_that_repeats_nothing_is_not_told_that_a_change_was_not_made() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![Then::LastWord]]);
        let mut client = ControlClient::connect(&socket).unwrap();
        let left = change(&mut client).unwrap_err();
        assert!(matches!(left, ControlError::ConnectionClosed), "{left:?}");
        assert!(left.may_have_been_carried_out());
        assert_eq!(daemons.join().unwrap().len(), 1);
    }

    #[test]
    fn the_next_daemon_learns_whom_the_connection_acts_for() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(
            &socket,
            vec![vec![accepted(), Then::Leave], vec![accepted(), listed()]],
        );
        let mut client = connect(&socket);
        client.authenticate(Authority::default()).unwrap();
        list(&mut client).unwrap();
        drop(client);
        let asked = daemons.join().unwrap();
        assert!(
            matches!(
                asked[..],
                [
                    ClientRequest::Authenticate { .. },
                    ClientRequest::Agent { .. },
                    ClientRequest::Authenticate { .. },
                    ClientRequest::Agent { .. },
                ]
            ),
            "{asked:?}"
        );
    }

    /// Such as a message with a key: the first daemon may have kept it.
    #[test]
    fn a_request_whose_answer_was_lost_is_not_said_to_have_done_nothing() {
        let _quick = takeover_time::quick();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![Then::Leave]]);
        let mut client = connect(&socket);
        let lost = list(&mut client).unwrap_err();
        assert!(lost.may_have_been_carried_out(), "{lost:?}");
        assert_eq!(daemons.join().unwrap().len(), 1);
    }

    #[test]
    fn a_request_that_ends_every_daemon_is_given_up() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(
            &socket,
            (0..LOST_ANSWERS).map(|_| vec![Then::Leave]).collect(),
        );
        let mut client = connect(&socket);
        assert!(list(&mut client).unwrap_err().is_connection_closed());
        assert_eq!(daemons.join().unwrap().len(), LOST_ANSWERS);
    }

    /// Another daemon wouldn't send what this connection watches.
    #[test]
    fn a_connection_that_watches_ends_with_its_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![accepted(), Then::Leave]]);
        let mut client = connect(&socket);
        client.request_strict(ClientRequest::WatchWork).unwrap();
        assert!(list(&mut client).unwrap_err().is_connection_closed());
        assert_eq!(daemons.join().unwrap().len(), 2);
    }

    #[test]
    fn a_caller_that_asks_again_by_itself_is_told_of_the_loss() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let daemons = serve(&socket, vec![vec![Then::Leave], vec![listed()]]);
        let mut client = connect(&socket);
        client.repeated_by(&socket, |client, redial| {
            assert!(change(client).unwrap_err().is_connection_closed());
            *client = redial.connect(Instant::now() + TAKEOVER).unwrap();
            list(client).unwrap();
        });
        assert!(client.outlasts());
        drop(client);
        assert_eq!(daemons.join().unwrap().len(), 2);
    }

    #[test]
    fn only_a_daemon_that_may_come_is_waited_for() {
        use std::os::unix::fs::OpenOptionsExt;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        let soon = || Some(Instant::now() + Duration::from_millis(200));
        let waited = || {
            let began = Instant::now();
            let refused = ControlClient::connect_through_takeover(&socket, soon());
            assert!(matches!(refused, Err(ControlError::Connect(_))));
            began.elapsed() >= Duration::from_millis(200)
        };
        assert!(!waited());
        // One that was killed left its socket behind.
        drop(crate::descriptor::bind(&socket).unwrap());
        assert!(!waited());
        fs::remove_file(&socket).unwrap();

        let paths = crate::daemon::RuntimePaths {
            directory: directory.path().to_owned(),
            socket: socket.clone(),
            lock: directory.path().join("cagentsd.lock"),
        };
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        let _lease = crate::daemon::HostLease::acquire_for_maintenance(&paths).unwrap();
        assert!(waited());
        let binding = socket.clone();
        let starting = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            serve(&binding, vec![vec![listed()]])
        });
        let mut client = connect(&socket);
        list(&mut client).unwrap();
        drop(client);
        starting.join().unwrap().join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_supervisor_that_holds_the_lease_is_about_to_start_a_daemon() {
        use std::{
            io::Write,
            os::unix::{fs::OpenOptionsExt, process::CommandExt},
            process::Command,
        };

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_FILE_NAME);
        // Named after the program file, as the kernel names it.
        let returns = |name: &str, held: bool| {
            let program = directory.path().join(name);
            let _ = fs::remove_file(&program);
            std::os::unix::fs::symlink("/bin/sleep", &program).unwrap();
            let mut holder = Command::new(program)
                .arg0("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let mut lease = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(directory.path().join("cagentsd.lock"))
                .unwrap();
            writeln!(lease, r#"{{"pid":{},"turn":2}}"#, holder.id()).unwrap();
            if held {
                lease.lock().unwrap();
            }
            let returns = daemon_returns(&socket);
            holder.kill().unwrap();
            holder.wait().unwrap();
            returns
        };
        assert!(!daemon_returns(&socket));
        assert!(!returns("cagents-keeper", false));
        assert!(!returns("cagentsd", true));
        assert!(returns("cagents-keeper", true));
    }

    #[test]
    fn the_first_pauses_are_short() {
        let mut pauses = Pauses::begin();
        let began = Instant::now();
        for _ in 0..3 {
            pauses.pause(began + TAKEOVER);
        }
        let elapsed = began.elapsed();
        assert!(elapsed >= Duration::from_millis(175), "{elapsed:?}");
        // None goes past the end of the search.
        pauses.pause(Instant::now());
        assert_eq!(pauses.taken, 4);
    }
}
