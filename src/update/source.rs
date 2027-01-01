//! Upgrade-only access to an authenticated source daemon. Ordinary application
//! clients continue to require a fully matched protocol.
mod discovery;
mod interrupts;
mod turns;

pub(super) use interrupts::Interrupts;
pub(super) use turns::TurnReview;

use super::{UpdateError, floor_display::can_be_resumed, impact, invalid};
use crate::{
    control::{ChatCloseError, ControlClient, ControlError},
    model::{HostSessionProof, TerminalId},
    pinned_process::{PinnedProcess, peer_credentials},
};
use std::{
    collections::BTreeMap,
    io,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
#[cfg(test)]
use std::{
    fs::{self, File},
    os::fd::AsRawFd,
};

/// A source daemon authenticated at the protocol it serves: its exact local
/// peer is pinned and rechecked against the kernel-held lease per request.
pub struct Client {
    pub(super) client: ControlClient,
    pub(super) peer: Peer,
    /// How long requests the source refuses as busy are asked again.
    busy: BusyPatience,
    busy_pause: Duration,
    attempt_allowance: Duration,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PrepareError {
    #[error("{0}")]
    Refused(UpdateError),
    #[error(
        "The source preparation was not confirmed: {0}. Its checkpoint and owners require inspection; preparation was not retried and automatic recovery was not authorized"
    )]
    Unconfirmed(UpdateError),
    /// The source stayed busy with another operation past every retry. It
    /// admitted nothing, so the update ends without stopping anything.
    #[error("{0}")]
    Busy(UpdateError),
    #[error("{0}")]
    Invalid(UpdateError),
}

/// How long a confirmed preparation keeps retrying a source that is busy with
/// another operation. Each attempt keeps the full reply allowance, so a slow
/// acceptance is never misread as an unconfirmed one.
const PREPARE_BUSY_PATIENCE: Duration = Duration::from_secs(60);
/// How long any source request refused as busy waits before it is asked again.
/// Each attempt first queues for exclusive admission, holding back other
/// clients' ordinary requests, so the pause gives them room in between.
const SOURCE_BUSY_PAUSE: Duration = Duration::from_secs(1);

/// How long one exclusive source request can take even when it is admitted:
/// the daemon queues a stop preflight or confirmation for exclusive admission
/// for up to 2.5 s (`host::client::exclusive_patience`), and then answers.
/// A request sharing a deadline is not sent with less than this left, so a run
/// of such requests ends near its deadline however the source is loaded; only
/// an admitted reply slower than the remaining half second can run past it.
const SOURCE_ATTEMPT_ALLOWANCE: Duration = Duration::from_secs(3);

/// How long one source request that the source refused while finishing another
/// operation keeps being asked again, unless its caller shares one deadline
/// across several requests. Such a refusal changed nothing, so asking again is
/// safe; the caller is already waiting on the answer.
const SOURCE_BUSY_PATIENCE: Duration = Duration::from_secs(30);

/// How long source requests refused as busy keep being asked again.
#[derive(Clone, Copy, Debug)]
pub enum BusyPatience {
    /// Each request may be asked again for this long.
    PerRequest(Duration),
    /// Every request shares this deadline, so a run of several requests ends
    /// within a known time however busy the source stays: no attempt starts
    /// unless its admission wait and a prompt reply fit before the deadline.
    Until(Instant),
}

impl BusyPatience {
    /// Each request is asked again for [`SOURCE_BUSY_PATIENCE`].
    pub(crate) const PER_REQUEST: Self = Self::PerRequest(SOURCE_BUSY_PATIENCE);
    /// Each request is asked once; a busy refusal is final.
    #[cfg(any(feature = "host", test))]
    pub const ONCE: Self = Self::PerRequest(Duration::ZERO);

    /// One deadline, `patience` from now, for every request that uses it.
    pub(crate) fn shared_for(patience: Duration) -> Self {
        Self::Until(Instant::now() + patience)
    }

    /// One deadline, [`SOURCE_BUSY_PATIENCE`] from now, for a run of requests
    /// that answers one question, such as a recovery check.
    pub(crate) fn for_one_run() -> Self {
        Self::shared_for(SOURCE_BUSY_PATIENCE)
    }

    fn give_up(self) -> Instant {
        match self {
            Self::PerRequest(patience) => Instant::now() + patience,
            Self::Until(deadline) => deadline,
        }
    }
}

/// Asks `attempt` again, after `pause`, while its error is `busy` and the
/// next attempt would start before `give_up`. Any other reply is final at once.
fn retrying_busy<T, E>(
    mut attempt: impl FnMut() -> Result<T, E>,
    busy: impl Fn(&E) -> bool,
    give_up: Instant,
    pause: Duration,
) -> Result<T, E> {
    loop {
        match attempt() {
            Err(error) if busy(&error) && Instant::now() + pause < give_up => {
                std::thread::sleep(pause);
            }
            reply => return reply,
        }
    }
}

fn prepare_retrying_busy(
    attempt: impl FnMut() -> Result<(u64, u64), PrepareError>,
    patience: Duration,
    pause: Duration,
) -> Result<(u64, u64), PrepareError> {
    retrying_busy(
        attempt,
        |error| matches!(error, PrepareError::Busy(_)),
        Instant::now() + patience,
        pause,
    )
}

/// What an inventory fence still refused as busy when its patience ended says.
/// The fence only issues an expiring capability, so the check changed nothing;
/// each caller says what was kept and what to retry.
pub(crate) const STILL_BUSY_TO_CHECK: &str = "The background service was busy finishing other operations, so the inventory check could not finish in time; the check itself changed nothing";
/// What a service stop's preflight or confirmation still refused as busy when
/// its patience ended says. Neither changed anything.
pub(crate) const STILL_BUSY_TO_STOP: &str = "The background service was busy finishing other operations and refused the stop, so nothing was stopped. Retry the update once it finishes.";

/// One attempt of a request asked again while the source is busy.
enum Asked {
    /// The source's ownership no longer verifies; nothing was sent.
    Unverified(UpdateError),
    /// A shared deadline left too little time for another attempt, which
    /// was not sent.
    OutOfTime,
    Replied(ControlError),
}

/// Whether a read-only request may be asked again: the source was busy, or a
/// terminal it is closing hadn't finished yet, which ends by itself. Never for
/// a request that stops or changes something.
fn settles_for_a_read(error: &ControlError) -> bool {
    error.is_daemon_busy()
        || matches!(
            error,
            ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
                retryable: true,
                ..
            }
        )
}

impl From<PrepareError> for UpdateError {
    fn from(error: PrepareError) -> Self {
        invalid(error.to_string())
    }
}

fn prepare_reply(reply: Result<(u64, u64), ControlError>) -> Result<(u64, u64), PrepareError> {
    reply.map_err(|error| {
        if error.is_daemon_busy() {
            PrepareError::Busy(invalid(match error.reason() {
                // A carried terminal's input, which the daemon names.
                reason if reason != crate::terminal_ipc::DAEMON_BUSY => format!(
                    "{reason}, so the background service did not checkpoint and stopped nothing. Update again once that input has been read."
                ),
                _ => "The background service stayed busy finishing another operation, so it did not checkpoint and the update was not installed. Retry the update.".to_owned(),
            }))
        } else if matches!(error, ControlError::Remote { .. }) {
            PrepareError::Refused(invalid(error.to_string()))
        } else {
            PrepareError::Unconfirmed(invalid(error.to_string()))
        }
    })
}

pub(crate) struct Peer {
    pid: u32,
    /// Pinned from the socket's kernel-recorded peer, so a later process
    /// reusing the number cannot authenticate this connection.
    process: PinnedProcess,
    socket: PathBuf,
}

impl Peer {
    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    /// Authenticate an already verified serving proof without protocol discovery.
    pub(super) fn confirm_serving(
        socket: &Path,
        executable: &Path,
        proof: &HostSessionProof,
    ) -> Result<(), UpdateError> {
        let stream = crate::control::connect_control_socket(socket, Duration::from_secs(5))?;
        let peer = Self::observe(&stream, socket)?;
        peer.verify(proof)?;
        if peer.executable()? != executable {
            return Err(invalid(
                "The background service does not belong to the confirmed installation",
            ));
        }
        peer.verify(proof)
    }

    pub(super) fn observe(stream: &UnixStream, socket: &Path) -> Result<Self, UpdateError> {
        let credentials = peer_credentials(stream)?;
        if credentials.uid != crate::daemon::current_uid() || credentials.pid <= 1 {
            return Err(invalid(
                "The upgrade source is not a background service of yours on this computer",
            ));
        }
        let process = PinnedProcess::open(credentials.pid).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                invalid("The original upgrade source has exited or changed")
            } else {
                error.into()
            }
        })?;
        let peer = Self {
            pid: credentials.pid,
            process,
            socket: socket.to_owned(),
        };
        peer.alive()?;
        Ok(peer)
    }

    pub(super) fn verify(&self, proof: &HostSessionProof) -> Result<(), UpdateError> {
        self.alive()?;
        let owner = crate::daemon::lease_owner(&self.socket.with_file_name("cagentsd.lock"), proof)
            .map_err(|_| {
                invalid("The upgrade source ownership changed; existing windows were kept open")
            })?;
        if owner != self.pid {
            return Err(invalid(
                "The upgrade socket does not belong to its exact background service lease",
            ));
        }
        self.alive()
    }

    pub(super) fn executable(&self) -> Result<PathBuf, UpdateError> {
        self.alive()?;
        self.process
            .executable()
            .map_err(|error| self.vanished(error))
    }

    fn alive(&self) -> Result<(), UpdateError> {
        if self.process.exited()? {
            return Err(invalid("The original upgrade source has exited or changed"));
        }
        Ok(())
    }

    fn vanished(&self, error: io::Error) -> UpdateError {
        if error.kind() == io::ErrorKind::NotFound {
            invalid("The original upgrade source has exited or changed")
        } else {
            error.into()
        }
    }
}

impl Client {
    pub fn connect(socket: &Path) -> Result<Self, ControlError> {
        if crate::device::is_remote() {
            return Err(ControlError::Configure(io::Error::other(
                "Cross-version application upgrades require the background service on this computer",
            )));
        }
        Self::connect_until(socket, Instant::now() + Duration::from_secs(5))
    }

    fn connect_until(socket: &Path, deadline: Instant) -> Result<Self, ControlError> {
        // The source may answer a newer Connect with an old error DTO. Read
        // only its bounded version header before choosing a decoder. Discovery
        // authorizes nothing: the selected client authenticates its own fresh
        // handshake, exact local peer and kernel-held lease below.
        Self::connect_selected(
            socket,
            deadline,
            discovery::discover_qualified_protocol(socket, deadline)?,
        )
    }

    fn connect_selected(
        socket: &Path,
        deadline: Instant,
        protocol: u16,
    ) -> Result<Self, ControlError> {
        if !is_qualified_source(protocol) {
            return Err(ControlError::Configure(io::Error::other(
                unsupported_source(protocol),
            )));
        }
        Self::connect_authenticated(socket, deadline, |stream| {
            ControlClient::from_stream_at_source_protocol(stream, deadline, protocol)
        })
    }

    /// Read from the daemon at this executable's own protocol, without source admission.
    pub(super) fn connect_matched(socket: &Path) -> Result<Self, ControlError> {
        Self::connect_matched_until(socket, Instant::now() + Duration::from_secs(5))
    }

    fn connect_matched_until(socket: &Path, deadline: Instant) -> Result<Self, ControlError> {
        Self::connect_authenticated(socket, deadline, |stream| {
            let client = ControlClient::from_stream_with_deadline(stream, deadline)?;
            // An older daemon that takes this build's requests is still the
            // one being replaced.
            if client.protocol() != crate::terminal_ipc::PROTOCOL_VERSION {
                return Err(ControlError::UnsupportedVersion {
                    actual: client.protocol(),
                });
            }
            Ok(client)
        })
    }

    /// Verification can also read a compatible older daemon during staging or
    /// rollback. The matched daemon never goes through source admission.
    pub(super) fn connect_inventory(socket: &Path) -> Result<Self, ControlError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (protocol, peer) = discovery::discover_protocol_and_peer(socket, deadline)?;
        let client = if protocol == crate::terminal_ipc::PROTOCOL_VERSION {
            Self::connect_matched_until(socket, deadline)?
        } else if protocol < crate::terminal_ipc::PROTOCOL_VERSION && is_qualified_source(protocol)
        {
            Self::connect_selected(socket, deadline, protocol)?
        } else {
            return Err(ControlError::UnsupportedVersion { actual: protocol });
        };
        peer.verify(client.proof())
            .map_err(|error| ControlError::Configure(io::Error::other(error.to_string())))?;
        Ok(client)
    }

    fn connect_authenticated(
        socket: &Path,
        deadline: Instant,
        handshake: impl FnOnce(UnixStream) -> Result<ControlClient, ControlError>,
    ) -> Result<Self, ControlError> {
        let stream = crate::control::connect_control_socket(
            socket,
            deadline.saturating_duration_since(Instant::now()),
        )
        .map_err(ControlError::Connect)?;
        let peer = Peer::observe(&stream, socket)
            .map_err(|error| ControlError::Configure(io::Error::other(error.to_string())))?;
        let client = handshake(stream)?;
        peer.verify(client.proof())
            .map_err(|error| ControlError::Configure(io::Error::other(error.to_string())))?;
        Ok(Self {
            client,
            peer,
            busy: BusyPatience::PER_REQUEST,
            busy_pause: SOURCE_BUSY_PAUSE,
            attempt_allowance: SOURCE_ATTEMPT_ALLOWANCE,
        })
    }

    /// Recheck the authenticated peer before each source request.
    fn verified(&mut self) -> Result<&mut ControlClient, UpdateError> {
        self.peer.verify(self.client.proof())?;
        Ok(&mut self.client)
    }

    /// Sets how long this client asks again a request the source refuses as
    /// busy, so a caller can share one deadline across several requests.
    pub(crate) fn with_busy_patience(mut self, busy: BusyPatience) -> Self {
        self.busy = busy;
        self
    }

    /// Sends `request`, which the source refuses before admitting anything
    /// while it finishes another operation, asking it again on the same
    /// connection within this client's busy patience. Ownership is rechecked
    /// before every attempt. Under a shared deadline, no attempt is sent
    /// unless its admission wait and a prompt reply fit before that deadline. A source still busy when
    /// patience ends is reported as [`UpdateError::SourceBusy`] with
    /// `still_busy`, naming the authenticated daemon; any other reply is final
    /// at once.
    fn asked_while_busy<T>(
        &mut self,
        request: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
        still_busy: &str,
    ) -> Result<T, UpdateError> {
        self.asked_while(ControlError::is_daemon_busy, request, still_busy)
    }

    /// [`Self::asked_while_busy`] for a request that only reads, which is also
    /// asked again while a terminal is closing. If that lasts, the source's
    /// own refusal is the error, since it names the terminal.
    fn read_while_settling<T>(
        &mut self,
        request: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
        still_busy: &str,
    ) -> Result<T, UpdateError> {
        self.asked_while(settles_for_a_read, request, still_busy)
    }

    fn asked_while<T>(
        &mut self,
        settles: fn(&ControlError) -> bool,
        mut request: impl FnMut(&mut ControlClient) -> Result<T, ControlError>,
        still_busy: &str,
    ) -> Result<T, UpdateError> {
        let (give_up, pause) = (self.busy.give_up(), self.busy_pause);
        let shared = matches!(self.busy, BusyPatience::Until(_));
        let allowance = self.attempt_allowance;
        // What the source last refused for, unless it was only busy.
        let mut refusal = None;
        let reply = retrying_busy(
            || {
                // Rechecked even when no time is left, so a busy result only
                // ever names a daemon that still owns the source.
                let client = self.verified().map_err(Asked::Unverified)?;
                if shared && Instant::now() + allowance > give_up {
                    return Err(Asked::OutOfTime);
                }
                request(client).map_err(|error| {
                    refusal = (!error.is_daemon_busy()).then(|| error.to_string());
                    Asked::Replied(error)
                })
            },
            |asked| matches!(asked, Asked::Replied(error) if settles(error)),
            give_up,
            pause,
        );
        match reply {
            Ok(reply) => Ok(reply),
            Err(Asked::Unverified(error)) => Err(error),
            Err(Asked::OutOfTime | Asked::Replied(_)) => Err(match refusal {
                Some(refusal) => invalid(refusal),
                None => UpdateError::SourceBusy {
                    serving: Box::new(self.proof().clone()),
                    message: still_busy.into(),
                },
            }),
        }
    }

    /// The authenticated local socket peer, for a read-only shutdown survivor
    /// census. This is a daemon PID, never a terminal-child PID from List.
    pub(crate) fn peer_pid(&self) -> u32 {
        self.peer.pid
    }

    pub fn protocol(&self) -> u16 {
        self.client.protocol()
    }

    pub fn proof(&self) -> &HostSessionProof {
        self.client.proof()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn require_workspace_reopened(&mut self) -> Result<(), UpdateError> {
        if self.protocol() != crate::terminal_ipc::PROTOCOL_VERSION {
            // An older daemon cannot be this verifier's managed successor.
            return Ok(());
        }
        self.asked_while_busy(
            |client| match client.workspace_registry_identity() {
                // An ordinary daemon may serve with no registry. A managed
                // replacement awaiting its required writers reports StoreBusy.
                Ok(_)
                | Err(ControlError::Remote {
                    code: crate::terminal_ipc::ProtocolErrorCode::Internal,
                    ..
                }) => Ok(()),
                Err(error) => Err(error),
            },
            "The replacement did not answer its workspace readiness check",
        )?;
        self.verified().map(drop)
    }

    /// The pidfd-pinned, lease-authenticated peer's executable. Installation
    /// pointers cannot establish which binary is actually serving this roster.
    pub(crate) fn serving_executable(&self) -> Result<PathBuf, UpdateError> {
        self.peer.verify(self.client.proof())?;
        let executable = self.peer.executable()?;
        self.peer.verify(self.client.proof())?;
        Ok(executable)
    }

    pub(crate) fn upgrade_impact(
        &mut self,
        policy: impact::Policy,
    ) -> Result<impact::DaemonImpact, UpdateError> {
        let deadline = Instant::now() + SOURCE_BUSY_PATIENCE;
        self.read_while_settling(
            |client| client.upgrade_impact_with_deadline(policy, deadline),
            STILL_BUSY_TO_CHECK,
        )
    }

    /// The commands the conversations in `daemon` run in the background, for
    /// a review to name. Naming them must not hold an update back, so a
    /// source that cannot say names none.
    pub(crate) fn running_commands(
        &mut self,
        daemon: &impact::DaemonImpact,
    ) -> BTreeMap<TerminalId, Vec<String>> {
        let stops = |id: TerminalId| {
            daemon.sessions.iter().any(|session| {
                session.id == id
                    && session.kind == impact::SessionKind::NativeChat
                    && session.disposition != impact::Disposition::Continues
            })
        };
        if !daemon.sessions.iter().any(|session| stops(session.id)) {
            return BTreeMap::new();
        }
        self.verified()
            .and_then(|client| {
                client
                    .chat_running_commands()
                    .map_err(|error| invalid(error.to_string()))
            })
            .inspect_err(|error| tracing::warn!(%error, "running commands were not read"))
            .unwrap_or_default()
            .into_iter()
            .filter(|running| stops(running.session))
            .map(|running| (running.session, running.commands))
            .collect()
    }

    /// The agents that run on without the consoles their panes show, for a
    /// failed verification to name. It fails either way, so a source that
    /// cannot say names none.
    pub(crate) fn disconnected_consoles(&mut self) -> Vec<crate::chat::unfinished::Chat> {
        use crate::chat::unfinished::{CONSOLE_DISCONNECTED, Request};
        self.verified()
            .and_then(|client| {
                client
                    .chat_unfinished(Request::Read)
                    .map_err(|error| invalid(error.to_string()))
            })
            .inspect_err(|error| tracing::warn!(%error, "disconnected consoles were not read"))
            .ok()
            .flatten()
            .unwrap_or_default()
            .chats
            .into_iter()
            .filter(|chat| chat.fact.kind == CONSOLE_DISCONNECTED)
            .collect()
    }

    pub(crate) fn prepare_confirmed_upgrade(
        &mut self,
        impact: impact::DaemonImpact,
        relaunch_agents: bool,
    ) -> Result<(u64, u64), PrepareError> {
        if impact.capability.proof != *self.proof() || !impact.ready() {
            return Err(PrepareError::Invalid(invalid(
                "The source migration capability no longer matches its reviewed ownership",
            )));
        }
        let pause = self.busy_pause;
        prepare_retrying_busy(
            || {
                let client = self.verified().map_err(PrepareError::Invalid)?;
                prepare_reply(client.prepare_confirmed_upgrade(impact.clone(), relaunch_agents))
            },
            PREPARE_BUSY_PATIENCE,
            pause,
        )
    }
}

impl Client {
    pub(crate) fn list(
        &mut self,
    ) -> Result<Vec<crate::terminal_ipc::TerminalDescriptor>, UpdateError> {
        self.verified()?
            .list()
            .map_err(|error| invalid(error.to_string()))
    }

    pub(crate) fn read_terminal_lineage<'a>(
        &mut self,
        inventory: &mut [crate::terminal_ipc::TerminalDescriptor],
        sources: impl IntoIterator<Item = &'a crate::model::TerminalSession>,
    ) -> Result<(), UpdateError> {
        self.verified()?
            .read_terminal_lineage(inventory, sources, Instant::now() + Duration::from_secs(30))
            .map_err(|error| invalid(error.to_string()))
    }

    /// The capability a service stop confirms. Preflight only issues an
    /// expiring capability, and a source that is busy or closing a terminal
    /// refuses it before issuing anything, so it is asked again meanwhile.
    pub(crate) fn shutdown_preflight(
        &mut self,
    ) -> Result<crate::terminal_ipc::ShutdownCapability, UpdateError> {
        let preflight =
            self.read_while_settling(ControlClient::shutdown_preflight, STILL_BUSY_TO_STOP)?;
        self.peer.verify(self.client.proof())?;
        Ok(preflight.capability)
    }

    pub(crate) fn confirm_shutdown(
        &mut self,
        capability: crate::terminal_ipc::ShutdownCapability,
    ) -> Result<crate::terminal_ipc::ShutdownOutcome, UpdateError> {
        if &capability.proof != self.proof() {
            return Err(invalid("The source changed before its confirmed stop"));
        }
        // The gate refuses a busy stop before reading its capability, so the
        // same capability is offered again; one that expires meanwhile is
        // answered as Expired, and the review starts over. Ownership is not
        // rechecked after the reply: an accepted stop lets the source exit.
        self.asked_while_busy(
            |client| client.confirm_shutdown(capability.clone()),
            STILL_BUSY_TO_STOP,
        )
    }

    /// The conversations the source lists, as it issued them.
    pub(crate) fn list_chats(&mut self) -> Result<Vec<crate::chat::Session>, UpdateError> {
        self.verified()?
            .list_chats()
            .map_err(|error| invalid(error.to_string()))
    }

    /// The conversations that a pane or an open agent shows and that ran in this
    /// source, also those it no longer [lists](Self::list_chats).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn saved_chats(&mut self) -> Result<Vec<crate::chat::Session>, UpdateError> {
        if self.protocol() < SAVED_CHATS_PROTOCOL {
            return Ok(Vec::new());
        }
        let proof = self.proof().clone();
        let (model, _) = self
            .verified()?
            .read_workspace_state()
            .map_err(|error| invalid(error.to_string()))?;
        Ok(chats_run_by(&proof, model))
    }

    /// A daemon-bound monotonic fence for the split terminal/chat inventory
    /// RPCs. Preflight only issues an ephemeral capability; it never stops,
    /// adopts or replays a session. No capability is confirmed by this reader.
    pub(crate) fn inventory_generation(&mut self) -> Result<u64, UpdateError> {
        let preflight =
            self.read_while_settling(ControlClient::shutdown_preflight, STILL_BUSY_TO_CHECK)?;
        self.peer.verify(self.client.proof())?;
        if preflight.capability.proof != *self.client.proof() {
            return Err(invalid(
                "The inventory fence belongs to another background service",
            ));
        }
        Ok(preflight.capability.inventory_generation)
    }

    /// Every admitted source has the exact recorded StartupState request,
    /// response and nested phase DTO in LIFECYCLE_VARIANTS.
    pub(crate) fn startup_state(
        &mut self,
    ) -> Result<crate::terminal_ipc::StartupState, UpdateError> {
        self.verified()?
            .startup_state()
            .map_err(|e| invalid(e.to_string()))
    }

    /// Capture history once, immediately before a confirmed service stop. The
    /// returned snapshot is not evidence that shutdown was accepted.
    pub fn capture_chat_snapshot(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, UpdateError> {
        self.verified()?
            .capture_chat_snapshot(session)
            .map_err(|error| invalid(error.to_string()))
    }

    /// As [`Self::capture_chat_snapshot`], or nothing where the source refuses.
    /// After an error its answer can still come, and would pass for the next
    /// one's.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn shown_chat(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<Option<crate::chat::Snapshot>, UpdateError> {
        match self.verified()?.capture_chat_snapshot(session) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(ControlError::Remote { .. }) => Ok(None),
            Err(error) => Err(invalid(error.to_string())),
        }
    }

    /// Ends one listed conversation through the source's own authenticated
    /// close: attached, as any client the source did not open must be, and
    /// answered only once the source confirms its provider's teardown. The
    /// person can resume a recorded one after the update, so that one keeps its
    /// schedule.
    pub(crate) fn close_chat(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ChatCloseError<UpdateError>> {
        let client = self.verified().map_err(ChatCloseError::not_sent)?;
        // Nothing could run or end the schedule of one that can't be resumed.
        // A source that predates this ends the schedule, as it always has.
        if can_be_resumed(&session) {
            client
                .request_named_until(
                    crate::terminal_ipc::named::ChatReopens { chat: session.id },
                    Instant::now() + SOURCE_ATTEMPT_ALLOWANCE,
                )
                .map_err(|error| ChatCloseError::not_sent(invalid(error.to_string())))?;
        }
        client
            .close_chat_with_snapshot_tracked(session)
            .map_err(|failure| ChatCloseError {
                error: invalid(failure.error.to_string()),
                sent: failure.sent,
            })
    }

    /// Reads the completed actor's held input through the same authenticated
    /// source. Older daemons may have no way to return an exact receipt.
    pub(crate) fn read_exited_chat_queue(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<Option<crate::chat::ExitedQueue>, UpdateError> {
        use crate::terminal_ipc::{
            EXITED_QUEUE_PAGE_BYTES, EXITED_QUEUE_PROTOCOL, RETIRED_QUEUE_ATTESTATION_PROTOCOL,
        };
        if self.protocol() < EXITED_QUEUE_PROTOCOL {
            return Ok(None);
        }
        // The update saves only bounded plain text. Avoid fetching the
        // rest of a large receipt with long messages or attachments.
        let retired = self.protocol() >= RETIRED_QUEUE_ATTESTATION_PROTOCOL
            && session.native_continuity.is_supported_retained_actor();
        let client = self.verified()?;
        // A helper never leaves a receipt of its own. One kept for its
        // conversation holds what another actor of it left, perhaps under
        // another account, and says nothing of what this one held.
        if retired {
            client.read_retired_queue_attestation_bounded(session, EXITED_QUEUE_PAGE_BYTES)
        } else {
            client.read_exited_chat_queue_bounded(session, Some(EXITED_QUEUE_PAGE_BYTES))
        }
        .map_err(|error| invalid(error.to_string()))
    }

    pub(crate) fn commit_exited_chat_queue(
        &mut self,
        session: crate::chat::Session,
        queue_ids: Vec<String>,
    ) -> Result<(), UpdateError> {
        self.verified()?
            .commit_exited_chat_queue(session, queue_ids)
            .map_err(|error| invalid(error.to_string()))
    }
}

pub(super) struct InstalledIdentity {
    pub protocol: u16,
    pub proof: Option<HostSessionProof>,
    peer: Option<Peer>,
    deadline: Instant,
}

impl InstalledIdentity {
    /// Check continuity of an already authenticated owner across an inspection.
    /// This grants no new routing authority and does not renew either TTL: the
    /// caller must separately authenticate the fresh observation's executable.
    pub(super) fn verify_same_owner(&self, after: &Self) -> Result<(), UpdateError> {
        match (&self.peer, &after.peer, &self.proof, &after.proof) {
            (Some(before), Some(current), Some(proof), Some(after_proof))
                if self.protocol == after.protocol
                    && proof == after_proof
                    && matches!(before.process.is_same_process(&current.process), Ok(true))
                    && before.socket == current.socket =>
            {
                before.verify(proof)?;
                current.verify(after_proof)?;
                before.verify(proof)
            }
            _ => Err(invalid(
                "The original installed source changed during update inspection",
            )),
        }
    }

    pub(super) fn verify_owner(&self, executable: Option<&Path>) -> Result<(), UpdateError> {
        if Instant::now() >= self.deadline {
            return Err(invalid("The installed source inspection timed out"));
        }
        match (&self.peer, &self.proof, executable) {
            (Some(peer), Some(proof), Some(expected)) => {
                peer.verify(proof)?;
                let current = peer.executable()?;
                if current != expected {
                    return Err(invalid(
                        "The installed source owner changed before worker selection",
                    ));
                }
                peer.verify(proof)?;
            }
            (None, None, None) => absent_source(None)?,
            _ => {
                return Err(invalid(
                    "The source has no matching owned installed coordinator",
                ));
            }
        }
        if Instant::now() >= self.deadline {
            return Err(invalid("The installed source inspection timed out"));
        }
        Ok(())
    }
}

/// The conversations in `model` that ran in the service of `proof`, each once.
/// A pane and an agent can disagree on one, and the service knows which is right.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn chats_run_by(
    proof: &HostSessionProof,
    model: crate::workspace_model::WorkspaceModel,
) -> Vec<crate::chat::Session> {
    use crate::{agent_execution::HostedSession, model::CardKind};
    let panes = model.views.into_iter().flat_map(|view| view.panes);
    let shown = panes.filter_map(|pane| match pane.kind {
        CardKind::Chat(chat) => Some(chat),
        _ => None,
    });
    let agents = model.agents.into_iter().filter(|agent| !agent.closed);
    let run = agents.filter_map(|agent| match agent.session {
        Some(HostedSession::Chat(chat)) => Some(chat),
        _ => None,
    });
    let mut chats = Vec::new();
    for chat in shown.chain(run) {
        if chat.proof.as_ref() == Some(proof) && !chats.contains(&chat) {
            chats.push(chat);
        }
    }
    chats
}

/// Frozen lifecycle and inspector contract, using the wire variant names.
/// Named variants define each qualified operation; unselected commands grant
/// no source authority. Remaining reachable payloads, including errors and
/// historical unsolicited chat traffic, must match in full.
/// ShutdownV1 includes preflight, stop and confirmed shutdown; List/BuildInfo
/// include status reads. StartupState and every nested phase are frozen for
/// readiness checks on every qualified source. A source sends the chat
/// events in [`UNSOLICITED_SINCE`] unasked once its protocol has them.
/// Keep this beside source admission so adding support always runs the proof.
#[cfg(any(test, feature = "test-support"))]
pub const LIFECYCLE_VARIANTS: &[(&str, &[&str])] = &[
    (
        "ClientRequest",
        &[
            "Connect",
            "List",
            "ChatList",
            "ChatCommand",
            "Agent",
            "ChatStart",
            "ChatAttach",
            "ChatVisibility",
            "ChatRead",
            "ChatClose",
            "ChatDetach",
            "ResolveUpgradeChat",
            "Shutdown",
            "ShutdownV1",
            "PrepareUpgrade",
            "UpgradeImpact",
            "PrepareConfirmedUpgrade",
            "BuildInfo",
            "StartupState",
        ],
    ),
    (
        "ServerResponse",
        &[
            "connected",
            "listed",
            "chat_listed",
            "chat_attached",
            "chat_snapshot",
            "chat_update",
            "chat_closed",
            "detached",
            "accepted",
            "upgrade_chat_resolved",
            "shutdown_accepted",
            "shutdown_preflight",
            "shutdown_outcome",
            "upgrade_impact",
            "upgrade_prepared",
            "build_info",
            "startup_state",
            "agent",
        ],
    ),
    ("cagents::chat::Command", &["Interrupt", "StopSubagent"]),
    (
        "cagents::agent_execution::Operation",
        &["Directory", "Control"],
    ),
    ("cagents::agent_execution::Control", &["Interrupt"]),
    (
        "cagents::agent_execution::Reply",
        &["Directory", "Requests"],
    ),
    (
        "ServerMessage",
        &[
            "response",
            "error",
            "host_shutting_down",
            "chat_changed",
            "chat_observed",
            "chat_activity",
            "chat_account_usage",
        ],
    ),
];

/// Chat events a source sends attached clients unasked, from the protocol
/// that introduced each. The source clients accept them, so a source serving
/// one must send it as this build reads it.
#[cfg(any(test, feature = "test-support"))]
pub const UNSOLICITED_SINCE: &[(&str, &str, u16)] = &[
    ("ServerMessage", "chat_limit", 160),
    ("ServerMessage", "chat_agent_addresses", 173),
    ("ServerMessage", "chat_active_model", 182),
    ("ServerMessage", "terminal_worker", 183),
    (
        "ServerMessage",
        "chat_queue_ended",
        crate::terminal_ipc::EXITED_QUEUE_PROTOCOL,
    ),
];

/// The release from which a source is asked for its saved workspace.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    test,
    feature = "test-support"
))]
const SAVED_CHATS_PROTOCOL: u16 = 318;

/// Lifecycle requests and their replies that the source clients use only with
/// a source whose protocol has them, from the protocol that introduced each.
/// From there they are frozen like the rest of [`LIFECYCLE_VARIANTS`].
#[cfg(any(test, feature = "test-support"))]
pub const LIFECYCLE_SINCE: &[(&str, &str, u16)] = &[
    ("ClientRequest", "ListPage", 190),
    ("ServerResponse", "listed_page", 190),
    (
        "ClientRequest",
        "ChatReadExitedQueue",
        crate::terminal_ipc::EXITED_QUEUE_PROTOCOL,
    ),
    (
        "ServerResponse",
        "chat_exited_queue",
        crate::terminal_ipc::EXITED_QUEUE_PROTOCOL,
    ),
    (
        "ClientRequest",
        "ChatCommitExitedQueue",
        crate::terminal_ipc::EXITED_QUEUE_PROTOCOL,
    ),
    (
        "ClientRequest",
        "ChatReadRetiredQueueAttestation",
        crate::terminal_ipc::RETIRED_QUEUE_ATTESTATION_PROTOCOL,
    ),
    (
        "ClientRequest",
        "ReadWorkspaceSnapshot",
        SAVED_CHATS_PROTOCOL,
    ),
    ("ServerResponse", "workspace_snapshot", SAVED_CHATS_PROTOCOL),
    ("ClientRequest", "ChatListPage", 236),
    ("ServerResponse", "chat_listed_page", 236),
    (
        "ClientRequest",
        "ReadTerminalLineage",
        crate::terminal_ipc::TERMINAL_LINEAGE_PROTOCOL,
    ),
    (
        "ServerResponse",
        "terminal_lineage",
        crate::terminal_ipc::TERMINAL_LINEAGE_PROTOCOL,
    ),
];

/// An installed build a live update may start from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReleasedSource {
    pub(crate) protocol: u16,
    /// The build users run it as, which the refusal names.
    pub(crate) release: &'static str,
}

/// The installed builds live updates start from, besides the current matched
/// release, by the protocol their daemons serve. Each is pinned by its own
/// number: bumping `PROTOCOL_VERSION` must not drop the build users are
/// running, as 174 once dropped 173. Retire one only on purpose, by moving it
/// to [`RETIRED_SOURCES`]; `scripts/check-update-sources` requires every
/// protocol recorded since live-update qualification began to be in one of
/// the two lists when it's older than the current one.
///
/// Historical DTO recordings do not grant admission: every source also needs
/// the complete readiness, census and recovery flow, and a rehearsal.
pub(crate) const RELEASED_SOURCES: &[ReleasedSource] = &[
    ReleasedSource {
        protocol: 156,
        release: "desktop 0.1.3+local.991daa43e",
    },
    ReleasedSource {
        protocol: 173,
        release: "0.1.3+local.43678f2fb",
    },
    ReleasedSource {
        protocol: 175,
        release: "0.1.3+local.c73002744",
    },
    ReleasedSource {
        protocol: 177,
        release: "0.1.3+local.374370965",
    },
    ReleasedSource {
        protocol: 178,
        // The published 3b1e81a4d and main's f016f047b share this protocol.
        release: "0.1.3+local.3b1e81a4d",
    },
    ReleasedSource {
        protocol: 179,
        release: "0.1.3+local.43f253ef8",
    },
    ReleasedSource {
        protocol: 187,
        release: "0.1.3+local.ccd4134c6",
    },
    ReleasedSource {
        protocol: 191,
        // The maintainer's install before the first signed release, 0.2.0.
        release: "0.1.3+local.e8bbb84f2",
    },
    ReleasedSource {
        protocol: 198,
        // The signed releases 0.2.0 to 0.2.3 all serve it.
        release: "0.2.0–0.2.3",
    },
    ReleasedSource {
        protocol: 203,
        release: "0.2.4+local.cf5aa63a2",
    },
    ReleasedSource {
        protocol: 208,
        release: "0.2.4 local builds",
    },
    ReleasedSource {
        protocol: 209,
        release: "0.2.4 local builds",
    },
    ReleasedSource {
        protocol: 218,
        release: "0.2.4",
    },
    ReleasedSource {
        protocol: 253,
        release: "0.2.6",
    },
    ReleasedSource {
        protocol: 272,
        release: "0.2.7",
    },
    ReleasedSource {
        protocol: 273,
        release: "0.2.8",
    },
    ReleasedSource {
        protocol: 283,
        release: "0.2.9",
    },
    ReleasedSource {
        protocol: 304,
        release: "0.2.12",
    },
    ReleasedSource {
        protocol: 305,
        release: "0.2.15–0.2.18",
    },
    ReleasedSource {
        protocol: 318,
        release: "0.2.19",
    },
    ReleasedSource {
        protocol: 332,
        release: "0.2.20–0.2.25",
    },
    ReleasedSource {
        protocol: 334,
        release: "0.2.26",
    },
];

/// Baseline protocols retired since live-update qualification began.
/// Named capability revisions do not enter this list.
#[cfg(test)]
pub(crate) const RETIRED_SOURCES: &[(u16, &str)] = &[
    (160, "superseded before update sources were pinned"),
    (165, "superseded before update sources were pinned"),
    (166, "superseded before update sources were pinned"),
    (172, "superseded before update sources were pinned"),
    (174, "main served it under a day; never installed"),
    (176, "main served it under a day; never installed"),
    (
        180,
        "intermediate #2783 protocol; superseded by 181 without a qualified installed update source",
    ),
    (
        181,
        "intermediate #2815 protocol; superseded by 182 without a qualified installed update source",
    ),
    (
        182,
        "intermediate #2801 protocol; superseded by 183 without a qualified installed update source",
    ),
    (
        183,
        "intermediate #2798 protocol; superseded by 184 without a qualified installed update source",
    ),
    (
        184,
        "intermediate #2621 protocol; superseded by 185 without a qualified installed update source",
    ),
    (
        185,
        "intermediate #2475 protocol; superseded by 186 without a qualified installed update source",
    ),
    (
        186,
        "intermediate #2491 protocol; superseded by 187 without a qualified installed update source",
    ),
    (
        188,
        "intermediate #3075 protocol; superseded by 189 without a qualified installed update source",
    ),
    (
        189,
        "intermediate #3149 protocol; superseded by 190 without a qualified installed update source",
    ),
    (
        190,
        "intermediate #3209 protocol; superseded by 191 without a qualified installed update source",
    ),
    (
        193,
        "intermediate #3547 protocol; superseded by 194 without a qualified installed update source",
    ),
    (
        194,
        "intermediate #3459 protocol; superseded by 195 without a qualified installed update source",
    ),
    (
        195,
        "intermediate #3510 protocol; superseded by 196 without a qualified installed update source",
    ),
    (
        196,
        "intermediate #3670 protocol; superseded by 197 without a qualified installed update source",
    ),
    (
        197,
        "intermediate #3708 protocol; superseded by 198 without a qualified installed update source",
    ),
    (
        199,
        "intermediate #3777 protocol; superseded by 200 without a qualified installed update source",
    ),
    (
        200,
        "intermediate #3774 protocol; superseded by 201 without a qualified installed update source",
    ),
    (
        201,
        "intermediate #3672 protocol; superseded by 202 without a qualified installed update source",
    ),
    (
        202,
        "intermediate #3840 protocol; no release qualified as a live-update source",
    ),
    (
        205,
        "intermediate #3959 protocol; superseded by 206 without a qualified installed update source",
    ),
    (
        206,
        "#4227 protocol; main encoded the queue-hold capability at an unrecorded position and no installed update source was qualified",
    ),
    (
        207,
        "intermediate #4235 protocol; no released install was qualified as a live-update source",
    ),
    (
        210,
        "intermediate #4258 protocol; superseded by 211 without a qualified installed update source",
    ),
    (
        211,
        "intermediate #4481 protocol; superseded by 212 without a qualified installed update source",
    ),
    (
        212,
        "intermediate #4451 protocol; superseded by 213 without a qualified installed update source",
    ),
    (
        213,
        "intermediate #4489 protocol; superseded by 214 without a qualified installed update source",
    ),
    (
        214,
        "intermediate #4502 protocol; superseded by 215 without a qualified installed update source",
    ),
    (
        215,
        "intermediate #4512 protocol; superseded by 216 without a qualified installed update source",
    ),
    (
        216,
        "intermediate #4514 protocol; superseded by 217 without a qualified installed update source",
    ),
    (
        217,
        "intermediate #4527 protocol; superseded by 218 without a qualified installed update source",
    ),
    (
        219,
        "intermediate #4650 protocol; no released install was qualified as a live-update source",
    ),
    (
        220,
        "intermediate #4653 protocol; superseded by 221 without a qualified installed update source",
    ),
    (
        221,
        "intermediate #4660 protocol; no released install was qualified as a live-update source",
    ),
    (
        222,
        "the intermediate protocol from #4690 has no release qualified for live update",
    ),
    (
        223,
        "the intermediate protocol from #4736 has no release qualified for live update",
    ),
    (
        224,
        "the intermediate protocol from #4004 has no release qualified for live update",
    ),
    (
        225,
        "the intermediate protocol from #3271 has no release qualified for live update",
    ),
    (
        226,
        "the intermediate protocol from #4879 has no release qualified for live update",
    ),
    (
        227,
        "the intermediate protocol from #4890 has no release qualified for live update",
    ),
    (
        228,
        "the intermediate protocol from #4818 has no release qualified for live update",
    ),
    (
        229,
        "the intermediate protocol from #4974 has no release qualified for live update",
    ),
    (
        230,
        "the intermediate protocol from #4955 has no release qualified for live update",
    ),
    (
        231,
        "the intermediate protocol from #4925 has no release qualified for live update",
    ),
    (
        236,
        "the intermediate protocol from #4941 has no release qualified for live update",
    ),
    (
        237,
        "the intermediate protocol from #4816 has no release qualified for live update",
    ),
    (
        240,
        "the intermediate protocol from #5012 has no release qualified for live update",
    ),
    (
        241,
        "the intermediate protocol from #5113 has no release qualified for live update",
    ),
    (
        242,
        "the intermediate protocol from #5149 has no release qualified for live update",
    ),
    (
        243,
        "the intermediate protocol from #5175 has no release qualified for live update",
    ),
    (
        244,
        "the intermediate protocol from #5203 has no release qualified for live update",
    ),
    (
        245,
        "the intermediate protocol from #5202 has no release qualified for live update",
    ),
    (
        250,
        "the intermediate protocol from #5275 has no release qualified for live update",
    ),
    (
        251,
        "the intermediate protocol from #5376 has no release qualified for live update",
    ),
    (
        252,
        "the intermediate protocol from #5398 has no release qualified for live update",
    ),
    (
        255,
        "the intermediate protocol from #5617 has no release qualified for live update",
    ),
    (
        256,
        "the intermediate protocol from #5557 has no release qualified for live update",
    ),
    (
        257,
        "the intermediate protocol from #5696 has no release qualified for live update",
    ),
    (
        258,
        "the intermediate protocol from #5722 has no release qualified for live update",
    ),
    (
        259,
        "the intermediate protocol from #5763 has no release qualified for live update",
    ),
    (
        261,
        "the intermediate protocol from #5795 has no release qualified for live update",
    ),
    (
        262,
        "the intermediate protocol from #5790 has no release qualified for live update",
    ),
    (
        263,
        "the intermediate protocol from #5940 has no release qualified for live update",
    ),
    (
        264,
        "the intermediate protocol from #6008 has no release qualified for live update",
    ),
    (
        265,
        "the intermediate protocol from #6021 has no release qualified for live update",
    ),
    (
        266,
        "the intermediate protocol from #5538 has no release qualified for live update",
    ),
    (
        267,
        "the intermediate protocol from #6330 has no release qualified for live update",
    ),
    (
        270,
        "the intermediate protocol from #6451 has no release qualified for live update",
    ),
    (
        271,
        "the intermediate protocol from #6423 has no release qualified for live update",
    ),
    (
        274,
        "the intermediate protocol from #6629 has no release qualified for live update",
    ),
    (
        275,
        "the intermediate protocol from #6743 has no release qualified for live update",
    ),
    (
        276,
        "the intermediate protocol from #6717 has no release qualified for live update",
    ),
    (
        277,
        "the intermediate protocol from #6804 has no release qualified for live update",
    ),
    (
        278,
        "the intermediate protocol from #6777 has no release qualified for live update",
    ),
    (
        279,
        "the intermediate protocol from #6831 has no release qualified for live update",
    ),
    (
        281,
        "the intermediate protocol from #6823 has no release qualified for live update",
    ),
    (
        282,
        "the intermediate protocol from #6844 has no release qualified for live update",
    ),
    (
        284,
        "the intermediate protocol from #6814 has no release qualified for live update",
    ),
    (
        285,
        "the intermediate protocol from #6914 has no release qualified for live update",
    ),
    (
        286,
        "the intermediate protocol from #7029 has no release qualified for live update",
    ),
    (
        287,
        "the intermediate protocol from #7302 has no release qualified for live update",
    ),
    (
        288,
        "the intermediate protocol from #7307 has no release qualified for live update",
    ),
    (
        289,
        "the intermediate protocol from #7390 has no release qualified for live update",
    ),
    (
        290,
        "the intermediate protocol from #7393 has no release qualified for live update",
    ),
    (
        291,
        "the intermediate protocol from #6470 has no release qualified for live update",
    ),
    (
        292,
        "the intermediate protocol from #7388 has no release qualified for live update",
    ),
    (
        293,
        "the intermediate protocol from #7417 has no release qualified for live update",
    ),
    (
        294,
        "the intermediate protocol from #7415 has no release qualified for live update",
    ),
    (
        295,
        "the intermediate protocol from #7470 has no release qualified for live update",
    ),
    (
        296,
        "the intermediate protocol from #7505 has no release qualified for live update",
    ),
    (
        297,
        "the intermediate protocol from #7542 has no release qualified for live update",
    ),
    (
        298,
        "the intermediate protocol from #7578 has no release qualified for live update",
    ),
    (
        299,
        "the intermediate protocol from #7598 has no release qualified for live update",
    ),
    (
        300,
        "the intermediate protocol from #6349 has no release qualified for live update",
    ),
    (
        301,
        "the intermediate protocol from #6162 has no release qualified for live update",
    ),
    (
        302,
        "the intermediate protocol from #7730 has no release qualified for live update",
    ),
    (
        303,
        "the intermediate protocol from #7744 has no release qualified for live update",
    ),
    (
        306,
        "the intermediate protocol from #8256 has no release qualified for live update",
    ),
    (
        307,
        "the intermediate protocol from #8381 has no release qualified for live update",
    ),
    (
        308,
        "the intermediate protocol from #8516 has no release qualified for live update",
    ),
    (
        309,
        "the intermediate protocol from #8611 has no release qualified for live update",
    ),
    (
        310,
        "the intermediate protocol from #8613 has no release qualified for live update",
    ),
    (
        311,
        "the intermediate protocol from #8620 has no release qualified for live update",
    ),
    (
        312,
        "the intermediate protocol from #8661 has no release qualified for live update",
    ),
    (
        313,
        "the intermediate protocol from #8667 has no release qualified for live update",
    ),
    (
        314,
        "the intermediate protocol from #8691 has no release qualified for live update",
    ),
    (
        315,
        "the intermediate protocol from #8697 has no release qualified for live update",
    ),
    (
        316,
        "the intermediate protocol from #8704 has no release qualified for live update",
    ),
    (
        317,
        "the intermediate protocol from #8706 has no release qualified for live update",
    ),
    (
        319,
        "the intermediate protocol from #8751 has no release qualified for live update",
    ),
    (
        320,
        "the intermediate protocol from #8885 has no release qualified for live update",
    ),
    (
        321,
        "the intermediate protocol from #8853 has no release qualified for live update",
    ),
    (
        322,
        "the intermediate protocol from #8906 has no release qualified for live update",
    ),
    (
        324,
        "the intermediate protocol from #9137 has no release qualified for live update",
    ),
    (
        325,
        "the intermediate protocol from #8935 has no release qualified for live update",
    ),
    (
        326,
        "the intermediate protocol from #9231 has no release qualified for live update",
    ),
    (
        327,
        "the intermediate protocol from #9361 has no release qualified for live update",
    ),
    (
        328,
        "the intermediate protocol from #9433 has no release qualified for live update",
    ),
    (
        329,
        "the intermediate protocol from #9512 has no release qualified for live update",
    ),
    (
        330,
        "the intermediate protocol from #9607 has no release qualified for live update",
    ),
    (
        331,
        "the intermediate protocol with returned drafts has no release qualified for live update",
    ),
    (333, "withdrawn in #11301 before any release"),
    (
        335,
        "the intermediate protocol from #12360 has no release qualified for live update",
    ),
    (
        336,
        "the intermediate protocol from #12153 has no release qualified for live update",
    ),
];

#[cfg(any(test, feature = "test-support"))]
pub fn protocols() -> impl Iterator<Item = u16> {
    RELEASED_SOURCES
        .iter()
        .map(|source| source.protocol)
        .filter(|&protocol| protocol != crate::terminal_ipc::PROTOCOL_VERSION)
        .chain([crate::terminal_ipc::PROTOCOL_VERSION])
}

/// Whether a live update may start from a daemon serving this protocol. Every
/// qualified source speaks this release's wire for the frozen lifecycle and
/// inspector subset, so one client serves them all.
pub fn is_qualified_source(protocol: u16) -> bool {
    protocol == crate::terminal_ipc::PROTOCOL_VERSION
        || RELEASED_SOURCES
            .iter()
            .any(|source| source.protocol == protocol)
}

pub(super) fn unsupported_source(protocol: u16) -> UpdateError {
    let release = if protocol > crate::terminal_ipc::PROTOCOL_VERSION {
        " Choose a newer release for the cold install."
    } else {
        ""
    };
    let released = RELEASED_SOURCES
        .iter()
        .map(|source| format!("protocol {} ({})", source.protocol, source.release))
        .collect::<Vec<_>>()
        .join(", ");
    let install = if cfg!(target_os = "macos") {
        "`sh /path/to/install-macos.sh`"
    } else {
        "`sh /path/to/install.sh` without --restart-daemon"
    };
    invalid(format!(
        "The running cagents service uses protocol {protocol}; live updates support only {released} and protocol {}. This source check did not request preparation or shutdown, or create an update checkpoint.{release} To cold-install safely: save your work, finish or close every chat and terminal, and quit every cagents window. Using the running build's matching CLI, run `cagents --no-start daemon stop --require-empty` (it refuses while any remain), then verify `cagents --no-start daemon status` reports stopped. Run the downloaded release's {install}, then reopen cagents.",
        crate::terminal_ipc::PROTOCOL_VERSION,
    ))
}

/// Authenticate an admitted source and retain its original peer through the
/// installed executable recheck. Discovery alone grants no update authority.
pub(super) fn inspect_installed_identity() -> Result<InstalledIdentity, UpdateError> {
    if crate::device::is_remote() {
        return Err(invalid(
            "Cross-version application upgrades require the background service on this computer",
        ));
    }
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    match discovery::discover_protocol_and_peer(&socket, deadline) {
        Ok((protocol, peer)) => {
            if !is_qualified_source(protocol) {
                return Err(unsupported_source(protocol));
            }
            let client = Client::connect_selected(&socket, deadline, protocol)
                .map_err(|error| invalid(error.to_string()))?;
            peer.verify(client.proof())?;
            Ok(InstalledIdentity {
                protocol,
                proof: Some(client.proof().clone()),
                peer: Some(peer),
                deadline,
            })
        }
        Err(ControlError::Connect(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            absent_source(None)?;
            Ok(InstalledIdentity {
                protocol: crate::terminal_ipc::PROTOCOL_VERSION,
                proof: None,
                peer: None,
                deadline,
            })
        }
        Err(error) => Err(invalid(error.to_string())),
    }
}

/// The inspector must receive the source's actual protocol and ownership, not
/// infer either from the newly installed coordinator executable.
pub(crate) fn inspect_identity(
    expected: Option<&HostSessionProof>,
) -> Result<(u16, Option<HostSessionProof>), UpdateError> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    match Client::connect(&socket) {
        Ok(client) => {
            if expected.is_some_and(|proof| proof != client.proof()) {
                return Err(invalid(
                    "The background service changed before pane inspection",
                ));
            }
            Ok((client.protocol(), Some(client.proof().clone())))
        }
        Err(ControlError::Connect(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            absent_source(expected)?;
            Ok((crate::terminal_ipc::PROTOCOL_VERSION, None))
        }
        Err(error) => Err(invalid(error.to_string())),
    }
}

fn absent_source(expected: Option<&HostSessionProof>) -> Result<(), UpdateError> {
    let paths =
        crate::daemon::RuntimePaths::discover().map_err(|error| invalid(error.to_string()))?;
    if expected.is_some()
        || crate::daemon::HostLease::is_held(&paths).map_err(|error| invalid(error.to_string()))?
    {
        return Err(invalid(
            "The source service is starting or stopping; existing windows were kept open",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod prepare_receipt_tests {
    use super::*;
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId},
        terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
            ServerEnvelope, ServerMessage, ServerResponse, ShutdownCapability, read_frame,
            write_frame,
        },
    };

    #[test]
    fn only_an_explicit_prepare_refusal_allows_destructive_fallback() {
        for outcome in [
            "accepted",
            "refused",
            "busy",
            "accepted-with-lost-ack",
            "foreign-ack",
        ] {
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("prepare-source"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("daemon"),
            };
            let daemon = impact::DaemonImpact {
                capability: ShutdownCapability {
                    proof: proof.clone(),
                    token: "confirmed-prepare".into(),
                    inventory_generation: 1,
                    live_terminals: 0,
                    background_subagents: 0,
                    background_identity: String::new(),
                    expires_at_unix_ms: i64::MAX,
                },
                policy: impact::Policy::WhenIdle,
                sessions: Vec::new(),
                blockers: Vec::new(),
            };
            let (stream, mut peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let server = std::thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(connect.request, ClientRequest::Connect { .. }));
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(connect.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: proof.clone(),
                                resumed: Vec::new(),
                            },
                        },
                    },
                )
                .unwrap();
                let prepare: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(
                    prepare.request,
                    ClientRequest::PrepareConfirmedUpgrade {
                        relaunch_agents: false,
                        ..
                    }
                ));
                if outcome == "accepted-with-lost-ack" {
                    // The old daemon accepted preparation and could have
                    // written Prepared, but its acknowledgement never arrives.
                    return;
                }
                let message = if outcome == "refused" {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "Cannot checkpoint this conversation",
                        false,
                    ))
                } else if outcome == "busy" {
                    ServerMessage::Error(ProtocolError::daemon_busy())
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::UpgradePrepared {
                            terminals: 0,
                            chats: 0,
                        },
                    }
                };
                let mut response = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(prepare.request_id),
                    proof,
                    message,
                };
                if outcome == "foreign-ack" {
                    response.proof.host_incarnation = HostIncarnation::new("another-daemon");
                }
                write_frame(&mut peer, &response).unwrap();
            });
            let mut client = ControlClient::from_stream(stream).unwrap();
            let reply = prepare_reply(client.prepare_confirmed_upgrade(daemon, false));
            match outcome {
                "accepted" => assert_eq!(reply.unwrap(), (0, 0)),
                "refused" => assert!(matches!(reply, Err(PrepareError::Refused(_)))),
                "busy" => assert!(matches!(reply, Err(PrepareError::Busy(_)))),
                _ => assert!(matches!(reply, Err(PrepareError::Unconfirmed(_)))),
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn a_legacy_busy_source_is_asked_again_on_the_same_connection_and_then_prepares() {
        const RELEASED_PROTOCOL: u16 = 198;
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("busy-source"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("daemon"),
        };
        let daemon = impact::DaemonImpact {
            capability: ShutdownCapability {
                proof: proof.clone(),
                token: "confirmed-prepare".into(),
                inventory_generation: 1,
                live_terminals: 0,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            },
            policy: impact::Policy::WhenIdle,
            sessions: Vec::new(),
            blockers: Vec::new(),
        };
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let server = std::thread::spawn(move || {
            let reply = |peer: &mut UnixStream, request_id, message| {
                write_frame(
                    peer,
                    &ServerEnvelope {
                        version: RELEASED_PROTOCOL,
                        request_id: Some(request_id),
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            reply(
                &mut peer,
                connect.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            );
            let mut prepares = Vec::new();
            for attempt in 0..3 {
                let prepare: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(
                    prepare.request,
                    ClientRequest::PrepareConfirmedUpgrade { .. }
                ));
                prepares.push(prepare.request_id);
                let message = if attempt < 2 {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::Internal,
                        crate::terminal_ipc::DAEMON_BUSY,
                        true,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::UpgradePrepared {
                            terminals: 2,
                            chats: 1,
                        },
                    }
                };
                reply(&mut peer, prepare.request_id, message);
            }
            prepares
        });
        let mut client = ControlClient::from_stream_at_source_protocol(
            stream,
            Instant::now() + Duration::from_secs(5),
            RELEASED_PROTOCOL,
        )
        .unwrap();
        let reply = prepare_retrying_busy(
            || prepare_reply(client.prepare_confirmed_upgrade(daemon.clone(), false)),
            Duration::from_secs(30),
            Duration::from_millis(1),
        );
        assert_eq!(reply.unwrap(), (2, 1));
        let prepares = server.join().unwrap();
        assert_eq!(prepares.len(), 3);
        assert!(prepares.windows(2).all(|pair| pair[0] < pair[1]));
    }

    /// Busy for a terminal's input says which, should the update give up.
    #[test]
    fn a_preparation_busy_with_terminal_input_names_the_terminal() {
        let busy = |message: &str| {
            prepare_reply(Err(ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::DaemonBusy,
                message: message.into(),
                retryable: true,
            }))
        };
        let Err(PrepareError::Busy(error)) = busy(
            "Build cannot be checkpointed: input it was sent is still pending, unread by the program in it",
        ) else {
            panic!("busy stays busy");
        };
        assert_eq!(
            error.to_string(),
            "Build cannot be checkpointed: input it was sent is still pending, unread by the program in it, so the background service did not checkpoint and stopped nothing. Update again once that input has been read."
        );
        let Err(PrepareError::Busy(error)) = busy(crate::terminal_ipc::DAEMON_BUSY) else {
            panic!("busy stays busy");
        };
        assert!(error.to_string().contains("finishing another operation"));
    }

    #[test]
    fn a_busy_source_is_asked_again_until_it_answers_or_patience_ends() {
        let busy = || PrepareError::Busy(invalid("busy"));
        let mut attempts = 0;
        let reply = prepare_retrying_busy(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(busy())
                } else {
                    Ok((1, 2))
                }
            },
            Duration::from_secs(30),
            Duration::from_millis(1),
        );
        assert_eq!((reply.unwrap(), attempts), ((1, 2), 3));

        // Other outcomes are final at once: retrying a refusal or an
        // unconfirmed preparation would not be safe.
        for outcome in [
            PrepareError::Refused(invalid("refused")),
            PrepareError::Unconfirmed(invalid("lost")),
        ] {
            let mut outcome = Some(outcome);
            let mut attempts = 0;
            let reply = prepare_retrying_busy(
                || {
                    attempts += 1;
                    Err(outcome.take().expect("asked again after a final outcome"))
                },
                Duration::from_secs(30),
                Duration::from_millis(1),
            );
            assert!(reply.is_err() && attempts == 1);
        }

        let mut attempts = 0;
        let reply = prepare_retrying_busy(
            || {
                attempts += 1;
                Err(busy())
            },
            Duration::from_millis(50),
            Duration::from_millis(10),
        );
        assert!(matches!(reply, Err(PrepareError::Busy(_))));
        assert!((1..=5).contains(&attempts), "{attempts} attempts");
    }

    /// A source client over a socket pair whose peer is this test process,
    /// which holds a private daemon lease recorded for the client's proof.
    struct LeasedSource {
        client: Client,
        _lease: File,
        /// Each request the source received, in order.
        asked: std::sync::mpsc::Receiver<ClientRequest>,
        server: std::thread::JoinHandle<()>,
        _directory: tempfile::TempDir,
    }

    /// 0.2.19 lists none whose idle provider it stopped, though it has its mode.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn saved_chats_are_the_ones_this_service_ran() {
        use crate::{
            agent_execution::{Agent, HostedSession},
            chat::Session,
            model::{CardId, CardKind, ChannelId},
            workspace_model::{
                WorkspaceModel,
                views::{Pane, Scope, View},
            },
        };
        let chat = |proof: &HostSessionProof| -> Session {
            serde_json::from_value(serde_json::json!({
                "id": TerminalId::new(),
                "launch": {
                    "provider": "Claude",
                    "recipe": {
                        "program": "claude",
                        "arguments": [],
                        "working_directory": "/repo",
                        "environment": {},
                    },
                    "session_id": "conversation",
                },
                "proof": proof,
            }))
            .unwrap()
        };
        let pane = |chat: &Session| Pane {
            id: CardId::new(),
            title: "Chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Chat(chat.clone()),
            scope: None,
        };
        let proof = lease_proof();
        let mut before = proof.clone();
        before.host_incarnation = crate::model::HostIncarnation::new("before");
        let channel = ChannelId::new();
        let agent = |chat: &Session, closed| Agent {
            session: Some(HostedSession::Chat(chat.clone())),
            closed,
            ..Agent::fixture_placed_in(channel)
        };
        let [shown, both, headless, closed] = std::array::from_fn(|_| chat(&proof));
        let mut later = shown.clone();
        later.launch.session_id = Some("continued".into());
        let model = WorkspaceModel {
            views: vec![View {
                panes: vec![pane(&shown), pane(&chat(&before)), pane(&both)],
                ..View::empty(Scope::Channel(channel))
            }],
            agents: vec![
                agent(&both, false),
                agent(&later, false),
                agent(&headless, false),
                agent(&closed, true),
            ],
            ..WorkspaceModel::default()
        };
        assert_eq!(chats_run_by(&proof, model), [shown, both, later, headless]);
    }

    fn lease_proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new("busy-source"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new("daemon"),
        }
    }

    fn write_lease(lease: &File, proof: &HostSessionProof) {
        use std::io::{Seek, SeekFrom};
        lease.set_len(0).unwrap();
        (&*lease).seek(SeekFrom::Start(0)).unwrap();
        serde_json::to_writer(
            lease,
            &serde_json::json!({"pid": std::process::id(), "proof": proof}),
        )
        .unwrap();
    }

    /// Answers each request with the next of `replies` on one connection.
    /// `before_reply` runs on the lease just before the reply with its index
    /// is written.
    fn leased_source(
        replies: Vec<ServerMessage>,
        before_reply: Option<(usize, fn(&File))>,
    ) -> LeasedSource {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let lease = fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(directory.path().join("cagentsd.lock"))
            .unwrap();
        // SAFETY: flock receives a live descriptor and no pointers.
        assert_eq!(
            unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let proof = lease_proof();
        write_lease(&lease, &proof);
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (sender, asked) = std::sync::mpsc::channel();
        let served = proof.clone();
        let held = lease.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            let reply = |peer: &mut UnixStream, request_id, message| {
                write_frame(
                    peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: served.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            reply(
                &mut peer,
                connect.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: served.clone(),
                        resumed: Vec::new(),
                    },
                },
            );
            for (index, message) in replies.into_iter().enumerate() {
                let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut peer) else {
                    return;
                };
                let _ = sender.send(request.request);
                if let Some((at, change)) = before_reply
                    && at == index
                {
                    change(&held);
                }
                reply(&mut peer, request.request_id, message);
            }
        });
        let socket = directory.path().join("cagentsd.sock");
        let observed = Peer::observe(&stream, &socket).unwrap();
        let client = Client {
            client: ControlClient::from_stream(stream).unwrap(),
            peer: observed,
            busy: BusyPatience::PER_REQUEST,
            busy_pause: Duration::from_millis(1),
            attempt_allowance: Duration::ZERO,
        };
        assert_eq!(client.proof(), &proof);
        LeasedSource {
            client,
            _lease: lease,
            asked,
            server,
            _directory: directory,
        }
    }

    impl LeasedSource {
        /// Ends the connection and returns every request the source received.
        fn finish(self) -> Vec<ClientRequest> {
            drop(self.client);
            self.server.join().unwrap();
            self.asked.try_iter().collect()
        }
    }

    fn retired_queue_session() -> crate::chat::Session {
        crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "offline-claude".into(),
                    arguments: Vec::new(),
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("retired-thread".into()),
                draft_model: None,
            },
            proof: Some(lease_proof()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        }
    }

    fn queue_reply(
        session: &crate::chat::Session,
        queued: Option<crate::terminal_ipc::ExitedQueuePage>,
    ) -> ServerMessage {
        ServerMessage::Response {
            response: ServerResponse::ChatExitedQueue {
                source: session.id,
                queued,
            },
        }
    }

    /// Not a receipt of its conversation, which another actor of it can have
    /// left with other messages.
    #[test]
    fn update_reads_the_exact_retired_queue_attestation() {
        let session = retired_queue_session();
        let attestation = crate::chat::ExitedQueue {
            messages: Vec::new(),
            account_scope: Some([7; 32]),
            confirmed_session: session.launch.session_id.clone(),
        };
        let bytes = postcard::to_allocvec(&attestation).unwrap();
        let page = crate::terminal_ipc::ExitedQueuePage {
            receipt: uuid::Uuid::new_v4(),
            total: bytes.len().try_into().unwrap(),
            offset: 0,
            bytes,
        };
        let mut source = leased_source(vec![queue_reply(&session, Some(page))], None);
        assert_eq!(
            source
                .client
                .read_exited_chat_queue(session.clone())
                .unwrap(),
            Some(attestation)
        );
        assert!(matches!(
            source.finish().as_slice(),
            [ClientRequest::ChatReadRetiredQueueAttestation { source: retired }]
                if retired == &session
        ));
    }

    #[test]
    fn update_acknowledges_the_exact_saved_queue() {
        let mut session = retired_queue_session();
        session.native_continuity = Default::default();
        let mut source = leased_source(
            vec![ServerMessage::Response {
                response: ServerResponse::Accepted,
            }],
            None,
        );
        let ids = vec!["first-held".to_owned(), "second-held".to_owned()];
        source
            .client
            .commit_exited_chat_queue(session.clone(), ids.clone())
            .unwrap();
        assert_eq!(
            source.finish(),
            [ClientRequest::ChatCommitExitedQueue {
                source: session,
                queue_ids: ids
            }]
        );
    }

    #[test]
    fn retaining_the_closed_queue_acknowledges_only_a_successful_stopped_pane_save() {
        for fail_save in [true, false] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let mut session = retired_queue_session();
            session.native_continuity = Default::default();
            let mut record = crate::upgrade::floor::Record::new(
                session.proof.clone().unwrap(),
                vec![session.clone()],
                Vec::new(),
            );
            record
                .acknowledge_snapshot(&session, Default::default())
                .unwrap();
            record
                .save_with_page_fallbacks_at(directory.path(), &[])
                .unwrap();
            let messages = vec![crate::chat::QueuedMessage::new(
                "held".into(),
                "Keep this draft".into(),
            )];
            let bytes = postcard::to_allocvec(&crate::chat::ExitedQueue {
                messages,
                confirmed_session: session.launch.session_id.clone(),
                account_scope: None,
            })
            .unwrap();
            let mut source = leased_source(
                vec![
                    queue_reply(
                        &session,
                        Some(crate::terminal_ipc::ExitedQueuePage {
                            receipt: uuid::Uuid::new_v4(),
                            total: bytes.len().try_into().unwrap(),
                            offset: 0,
                            bytes,
                        }),
                    ),
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                ],
                None,
            );
            if fail_save {
                let ledger = fs::read_dir(directory.path())
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                // Keep the ledger writable, but make the atomic queue rename fail.
                fs::create_dir(ledger.with_extension(format!("{}.queue", session.id))).unwrap();
            }
            let mut attempted = false;
            super::super::floor::retain_closed_queue(
                &session,
                &mut source.client,
                record,
                &mut super::super::resume_census::Capture::new(),
                |record| {
                    attempted = true;
                    assert!(record.snapshots.is_empty());
                    let result = record
                        .save_with_page_fallbacks_at(directory.path(), &[])
                        .map_err(invalid);
                    assert_eq!(result.is_err(), fail_save);
                    result
                },
            );
            assert!(attempted);
            let mut expected = vec![ClientRequest::ChatReadExitedQueue {
                source: session.clone(),
                execution: None,
            }];
            if !fail_save {
                expected.push(ClientRequest::ChatCommitExitedQueue {
                    source: session,
                    queue_ids: vec!["held".into()],
                });
            }
            assert_eq!(source.finish(), expected);
        }
    }

    #[test]
    fn update_reauthenticates_before_requesting_retired_queue_attestation() {
        let session = retired_queue_session();
        let mut source = leased_source(
            vec![queue_reply(&session, None), queue_reply(&session, None)],
            Some((0, |lease| {
                let taken = HostSessionProof {
                    host_incarnation: HostIncarnation::new("another-daemon"),
                    ..lease_proof()
                };
                write_lease(lease, &taken);
            })),
        );
        assert_eq!(
            source
                .client
                .read_exited_chat_queue(session.clone())
                .unwrap(),
            None
        );
        let error = source.client.read_exited_chat_queue(session).unwrap_err();
        assert!(error.to_string().contains("ownership changed"), "{error}");
        assert_eq!(source.finish().len(), 1);
    }

    fn busy() -> ServerMessage {
        ServerMessage::Error(ProtocolError::daemon_busy())
    }

    fn capability(generation: u64) -> ShutdownCapability {
        ShutdownCapability {
            proof: lease_proof(),
            token: "fence".into(),
            inventory_generation: generation,
            live_terminals: 0,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: i64::MAX,
        }
    }

    fn preflight(generation: u64) -> ServerMessage {
        ServerMessage::Response {
            response: ServerResponse::ShutdownPreflight(crate::terminal_ipc::ShutdownPreflight {
                capability: capability(generation),
            }),
        }
    }

    /// The inventory fence is refused before anything is issued while the
    /// daemon finishes another operation, so a recovery check asks again on
    /// the same connection instead of reporting the daemon's terminals missing.
    #[test]
    fn a_busy_source_is_asked_again_for_its_inventory_fence() {
        let mut source = leased_source(vec![busy(), busy(), preflight(7)], None);
        assert_eq!(source.client.inventory_generation().unwrap(), 7);
        assert_eq!(source.finish().len(), 3);
    }

    fn closing_terminal(retryable: bool) -> ServerMessage {
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "Terminal retirement is pending for Build",
            retryable,
        ))
    }

    /// Closing a terminal while an update is reviewed or waits refuses every
    /// look at the source until the close is done, and must not end the update.
    #[test]
    fn a_source_closing_a_terminal_is_asked_again_for_what_it_only_reads() {
        let expected = impact::DaemonImpact {
            capability: capability(7),
            policy: impact::Policy::WhenIdle,
            sessions: Vec::new(),
            blockers: Vec::new(),
        };
        let answer = ServerMessage::Response {
            response: ServerResponse::UpgradeImpact(expected.clone()),
        };
        let mut source = leased_source(
            vec![
                closing_terminal(true),
                busy(),
                answer,
                closing_terminal(true),
                preflight(7),
            ],
            None,
        );
        assert_eq!(
            source
                .client
                .upgrade_impact(impact::Policy::WhenIdle)
                .unwrap(),
            expected
        );
        assert_eq!(source.client.inventory_generation().unwrap(), 7);
        assert_eq!(source.finish().len(), 5);
    }

    /// Long beside what a busy computer adds to a sleep or a request.
    const PAUSE: Duration = Duration::from_millis(100);

    #[test]
    fn a_terminal_that_stays_unavailable_ends_the_look_in_the_sources_own_words() {
        let mut source = leased_source(vec![closing_terminal(false)], None);
        let error = source
            .client
            .upgrade_impact(impact::Policy::WhenIdle)
            .unwrap_err();
        assert!(error.to_string().contains("pending for Build"), "{error}");
        assert_eq!(source.finish().len(), 1);

        let mut source = leased_source(vec![closing_terminal(true); 200], None);
        source.client = source
            .client
            .with_busy_patience(BusyPatience::shared_for(5 * PAUSE));
        source.client.busy_pause = PAUSE;
        let error = source.client.inventory_generation().unwrap_err();
        assert!(
            matches!(&error, UpdateError::Invalid(message) if message.contains("pending for Build")),
            "{error:?}"
        );
        let fenced = source.finish().len();
        assert!((2..=6).contains(&fenced), "{fenced} fences");
    }

    /// The same refusal of a stop is final: only reads are asked again.
    #[test]
    fn a_stop_refused_for_a_closing_terminal_is_not_offered_again() {
        let mut source = leased_source(vec![closing_terminal(true)], None);
        let error = source.client.confirm_shutdown(capability(3)).unwrap_err();
        assert!(error.to_string().contains("pending for Build"), "{error}");
        assert_eq!(source.finish().len(), 1);
    }

    /// A confirmed stop refused as busy was refused before its capability was
    /// read, so the same capability is offered again and can be accepted.
    #[test]
    fn a_busy_stop_offers_the_same_capability_again() {
        let accepted = ServerMessage::Response {
            response: ServerResponse::ShutdownOutcome(
                crate::terminal_ipc::ShutdownOutcome::Accepted {
                    live_terminals_before: 1,
                    termination_requested: true,
                },
            ),
        };
        let mut source = leased_source(vec![busy(), accepted], None);
        let outcome = source.client.confirm_shutdown(capability(3)).unwrap();
        assert!(matches!(
            outcome,
            crate::terminal_ipc::ShutdownOutcome::Accepted { .. }
        ));
        let asked = source.finish();
        assert_eq!(asked.len(), 2);
        for request in asked {
            assert!(matches!(
                request,
                ClientRequest::ShutdownV1 {
                    operation: crate::terminal_ipc::ShutdownOperation::Confirm { capability: offered },
                    ..
                } if offered == capability(3)
            ));
        }
    }

    /// Ownership is rechecked before every attempt: a source whose lease
    /// changed while it was busy is never asked again.
    #[test]
    fn a_busy_source_is_reauthenticated_before_it_is_asked_again() {
        let mut source = leased_source(
            vec![busy(), preflight(7)],
            Some((0, |lease| {
                let taken = HostSessionProof {
                    host_incarnation: HostIncarnation::new("another-daemon"),
                    ..lease_proof()
                };
                write_lease(lease, &taken);
            })),
        );
        let error = source.client.inventory_generation().unwrap_err();
        assert!(error.to_string().contains("ownership changed"), "{error}");
        assert_eq!(source.finish().len(), 1);
    }

    /// A source still busy when patience ends names the daemon that refused
    /// and says that nothing changed. A shared deadline bounds a whole run of
    /// requests: once it has passed, the next request is not sent at all.
    #[test]
    fn a_source_still_busy_past_a_shared_deadline_says_nothing_changed() {
        let mut source = leased_source(vec![busy(); 200], None);
        source.client = source
            .client
            .with_busy_patience(BusyPatience::shared_for(5 * PAUSE));
        source.client.busy_pause = PAUSE;
        let started = Instant::now();
        let error = source.client.inventory_generation().unwrap_err();
        assert!(
            matches!(&error, UpdateError::SourceBusy { serving, message }
                if **serving == lease_proof() && message == STILL_BUSY_TO_CHECK),
            "{error:?}"
        );
        let fenced = source.asked.try_iter().count();
        assert!((2..=6).contains(&fenced), "{fenced} fences");
        // The retry stops once a pause would cross the deadline; be past it.
        std::thread::sleep(PAUSE + Duration::from_millis(10));
        let error = source.client.shutdown_preflight().unwrap_err();
        assert!(
            matches!(&error, UpdateError::SourceBusy { message, .. } if message == STILL_BUSY_TO_STOP)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(source.finish().is_empty());
    }

    /// Under a shared deadline an attempt is sent only if it can finish,
    /// admission wait included, before the deadline; a lone request with its
    /// own patience is always asked at least once.
    #[test]
    fn a_shared_deadline_sends_no_attempt_it_cannot_finish() {
        let mut source = leased_source(vec![preflight(7)], None);
        source.client.attempt_allowance = SOURCE_ATTEMPT_ALLOWANCE;
        source.client = source
            .client
            .with_busy_patience(BusyPatience::shared_for(Duration::from_secs(1)));
        let error = source.client.inventory_generation().unwrap_err();
        assert!(matches!(error, UpdateError::SourceBusy { .. }), "{error:?}");
        assert!(source.finish().is_empty());

        let mut source = leased_source(vec![preflight(7)], None);
        source.client.attempt_allowance = SOURCE_ATTEMPT_ALLOWANCE;
        source.client = source.client.with_busy_patience(BusyPatience::ONCE);
        assert_eq!(source.client.inventory_generation().unwrap(), 7);
        assert_eq!(source.finish().len(), 1);
    }

    #[test]
    fn current_generic_refusals_never_authorize_replaying_stop() {
        for (code, text, retryable) in [
            (ProtocolErrorCode::InvalidRequest, "Not now", false),
            (
                ProtocolErrorCode::Internal,
                crate::terminal_ipc::DAEMON_BUSY,
                true,
            ),
        ] {
            let mut source = leased_source(
                vec![ServerMessage::Error(ProtocolError::new(
                    code, text, retryable,
                ))],
                None,
            );
            let error = source.client.shutdown_preflight().unwrap_err();
            assert!(matches!(&error, UpdateError::Invalid(message) if message.contains(text)));
            assert_eq!(source.finish().len(), 1);
        }
    }
}

#[cfg(test)]
mod admission_message_tests {
    use super::*;

    #[test]
    fn live_sources_are_the_pinned_releases_and_the_current_release() {
        assert_eq!(
            protocols().collect::<Vec<_>>(),
            [
                156,
                173,
                175,
                177,
                178,
                179,
                187,
                191,
                198,
                203,
                208,
                209,
                218,
                253,
                272,
                273,
                283,
                304,
                305,
                318,
                332,
                334,
                crate::terminal_ipc::PROTOCOL_VERSION
            ]
        );
        for source in RELEASED_SOURCES {
            assert!(source.protocol < crate::terminal_ipc::PROTOCOL_VERSION);
            assert!(is_qualified_source(source.protocol));
        }
        for &(protocol, _) in RETIRED_SOURCES {
            assert!(!is_qualified_source(protocol), "protocol {protocol}");
        }
        for protocol in [0, 56, 68, 77, 119, 128, 160, 165, 174, 176, 180, 181, 182] {
            assert!(!is_qualified_source(protocol), "protocol {protocol}");
            let message = unsupported_source(protocol).to_string();
            assert!(message.contains(&format!("uses protocol {protocol}")));
            assert!(message.contains(&format!(
                "live updates support only protocol 156 (desktop 0.1.3+local.991daa43e), \
                 protocol 173 (0.1.3+local.43678f2fb), protocol 175 (0.1.3+local.c73002744), \
                 protocol 177 (0.1.3+local.374370965), protocol 178 (0.1.3+local.3b1e81a4d), \
                 protocol 179 (0.1.3+local.43f253ef8), protocol 187 (0.1.3+local.ccd4134c6), \
                 protocol 191 (0.1.3+local.e8bbb84f2), protocol 198 (0.2.0–0.2.3), \
                 protocol 203 (0.2.4+local.cf5aa63a2), protocol 208 (0.2.4 local builds), \
                 protocol 209 (0.2.4 local builds), protocol 218 (0.2.4), protocol 253 (0.2.6), \
                 protocol 272 (0.2.7), protocol 273 (0.2.8), protocol 283 (0.2.9), \
                 protocol 304 (0.2.12), protocol 305 (0.2.15–0.2.18), \
                 protocol 318 (0.2.19), protocol 332 (0.2.20–0.2.25), \
                 protocol 334 (0.2.26) and protocol {}.",
                crate::terminal_ipc::PROTOCOL_VERSION
            )));
            assert!(message.contains("did not request preparation or shutdown"));
            assert!(message.contains("--no-start daemon stop --require-empty"));
            let installer = if cfg!(target_os = "macos") {
                "install-macos.sh"
            } else {
                "install.sh"
            };
            assert!(message.contains(&format!("sh /path/to/{installer}")));
            assert!(!message.contains("Update it to a build serving protocol 156"));
        }
    }

    #[test]
    fn newer_service_names_a_newer_cold_install_without_stopping_it() {
        let message = unsupported_source(crate::terminal_ipc::PROTOCOL_VERSION + 1).to_string();
        assert!(message.contains("Choose a newer release for the cold install"));
        assert!(message.contains("did not request preparation or shutdown"));
    }
}
