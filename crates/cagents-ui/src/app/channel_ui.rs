use super::*;
use crate::model::{ChannelId, ProjectChannel};
use crate::sidebar::SidebarChannel;
use crate::workspace_model::ModelEdit;
use std::collections::BTreeMap;

mod checkout;
pub(in crate::app) use checkout::NewPanePlace;
pub(in crate::app) mod missing_checkout;

/// Closes the live sessions behind `sessions` on the daemon at `endpoint`, the
/// device they run on, by the identities the
/// daemon itself reports rather than the saved descriptors, together with the
/// source terminal a converted chat keeps running.
///
/// An agent that still runs as one of these conversations stays open: this
/// also gives up allocations nobody asked to close, such as a failed start.
pub(super) fn close_sessions(
    endpoint: crate::device::DeviceEndpoint,
    sessions: Vec<CardKind>,
) -> Result<(), String> {
    close_sessions_with(endpoint, sessions, OpenAgents::Keep)
}

/// [`close_sessions`] for conversations the user closed, which retires an
/// open agent that still runs as one whose actor is gone. A daemon stop keeps
/// such agents open while their conversations come back without a live
/// actor, and closing the card is how the user ends them.
pub(super) fn close_sessions_retiring_agents(
    endpoint: crate::device::DeviceEndpoint,
    sessions: Vec<CardKind>,
) -> Result<(), String> {
    close_sessions_with(endpoint, sessions, OpenAgents::Retire)
}

/// [`close_sessions_retiring_agents`] for conversations whose own close has
/// already confirmed they stopped: only an agent still open as one is left.
pub(super) fn retire_agents_of_stopped(
    endpoint: crate::device::DeviceEndpoint,
    sessions: Vec<CardKind>,
) -> Result<(), String> {
    close_sessions_with(endpoint, sessions, OpenAgents::RetireStopped)
}

/// [`close_sessions`] for a failed start a card gives up on its own, which
/// must leave an open agent that runs as the conversation alone, even where
/// the conversation's retained owner would otherwise be closed: that close
/// retires the agent too.
pub(super) fn close_sessions_sparing_agents(
    endpoint: crate::device::DeviceEndpoint,
    sessions: Vec<CardKind>,
) -> Result<(), String> {
    close_sessions_with(endpoint, sessions, OpenAgents::Spare)
}

/// Fresh replaces this exact conversation, rather than whichever conversation
/// currently occupies its native ID. A changed owner must be reconciled before
/// Fresh can be attempted again; inventory alone cannot authorize that change.
pub(super) fn close_captured_chat(
    endpoint: crate::device::DeviceEndpoint,
    source: crate::chat::Session,
) -> Result<(), String> {
    let socket = endpoint.socket_path().map_err(|error| error.to_string())?;
    let Some(mut client) =
        connect_for_chat_close(&socket, &source).map_err(ChatCloseConnectError::into_reason)?
    else {
        return Ok(());
    };
    close_captured_chat_with(&mut client, &source)
}

/// A connection to stop `source` over, or `None` when no daemon runs and it
/// is known to have ended with it. Nothing has been asked of the daemon yet
/// when this fails, so one that didn't answer, or doesn't run while the
/// provider can outlive it, is told apart from a refusal: the stop is still
/// to be sent.
pub(super) fn connect_for_chat_close(
    socket: &std::path::Path,
    source: &crate::chat::Session,
) -> Result<Option<crate::control::ControlClient>, ChatCloseConnectError> {
    let client = try_connect(socket).map_err(|error| {
        if unanswered(&error) {
            ChatCloseConnectError::Unanswered(cannot_close_sessions(&error))
        } else {
            ChatCloseConnectError::Refused(cannot_close_sessions(&error))
        }
    })?;
    if client.is_none() {
        no_daemon_captured_close_result(source).map_err(ChatCloseConnectError::Unanswered)?;
    }
    Ok(client)
}

/// Why nothing closes while no daemon can say whether a provider that
/// outlives it stopped.
pub(super) const STOP_UNCONFIRMED: &str = "Its agent may still be running, and only Cagents' background service can tell. Try again once it answers";

/// Whether `reason`, why a stop failed, is that no daemon was there to ask:
/// nothing refused it, and once one answers it says nothing true any more.
pub(super) fn awaits_service_to_stop(reason: &str) -> bool {
    reason.ends_with(STOP_UNCONFIRMED)
}

/// Why no connection was made to stop a conversation over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChatCloseConnectError {
    /// No daemon runs, or it didn't answer in time, or the connection
    /// broke: asked again later, it may well take the stop.
    Unanswered(String),
    /// Asking again changes nothing by itself.
    Refused(String),
}

impl ChatCloseConnectError {
    pub(super) fn into_reason(self) -> String {
        match self {
            Self::Unanswered(reason) | Self::Refused(reason) => reason,
        }
    }
}

/// Finding the daemon, or starting it, before a stop is tried again.
impl From<crate::terminal::HostedTerminalStartError> for ChatCloseConnectError {
    fn from(error: crate::terminal::HostedTerminalStartError) -> Self {
        use crate::terminal::HostedTerminalStartError as E;
        let slow = match &error {
            E::Connect(error) | E::HostProtocol(error) => unanswered(error),
            E::HostSocket { source, .. } => source.kind() != std::io::ErrorKind::PermissionDenied,
            E::HostReadyTimeout { .. } | E::UpdateInProgress(_) => true,
            _ => false,
        };
        let reason = error.to_string();
        if slow {
            Self::Unanswered(reason)
        } else {
            Self::Refused(reason)
        }
    }
}

/// Whether `error`, from connecting or a request, means only that the daemon
/// is slow, or goes or went away meanwhile. One of another version, or that
/// turns this window away, answers the same however often it is asked.
fn unanswered(error: &crate::control::ControlError) -> bool {
    use crate::{control::ControlError as E, terminal::ipc::FrameError};
    if daemon_leaves(error) {
        return true;
    }
    match error {
        E::Connect(error) => error.kind() != std::io::ErrorKind::PermissionDenied,
        E::ReplyTimeout { .. } | E::ConnectionClosed | E::Frame(FrameError::Io(_)) => true,
        E::NotSent(error) => unanswered(error),
        E::Remote { retryable, .. } | E::ConnectionRejected { retryable, .. } => *retryable,
        _ => false,
    }
}

/// Whether `error` is the answer of a daemon that is stopping or updating. It
/// did nothing and refuses the request for good, but the next daemon takes it.
pub(super) fn daemon_leaves(error: &crate::control::ControlError) -> bool {
    use crate::{control::ControlError as E, terminal::ipc::ProtocolErrorCode};
    let (E::Remote { code, message, .. } | E::ConnectionRejected { code, message, .. }) = error
    else {
        return false;
    };
    *code == ProtocolErrorCode::DaemonShutdownCommitted
        || crate::control::is_daemon_stopping(*code, message)
}

const CHAT_REPLACED: &str = "Another chat runs in its place, so nothing was stopped.";
const CHAT_WENT_ON: &str =
    "It was opened again or moved to another account since you ended it, so it wasn't stopped.";
const CHAT_MESSAGED_SINCE: &str = "It got a message since you ended it, so it wasn't stopped.";
const CHAT_HAS_QUEUE: &str = "A message is still waiting in it, so it wasn't stopped.";

/// What a stop asked for earlier finds of its chat.
#[derive(Debug, PartialEq)]
pub(super) enum ChatToStop {
    /// The chat to name in the stop.
    Here(crate::chat::Session),
    /// The process that runs the conversation now. The one that was to stop
    /// is gone, so stopping it would end nothing and yet be confirmed.
    Elsewhere(crate::chat::Session),
}

/// The chat to stop now for `source`, the chat as its pane closed. A daemon
/// that started since hosts it under a proof of its own, and takes only a
/// stop that names that.
///
/// One the window sends by itself, some time after the person asked for it at
/// `asked_at`, ends only the chat as it was then: not once it runs elsewhere
/// or on another account, or got a message since. Any of those refuses it,
/// for the person to ask again.
pub(super) fn chat_to_stop(
    client: &mut crate::control::ControlClient,
    source: &crate::chat::Session,
    asked_at: Option<std::time::SystemTime>,
) -> Result<ChatToStop, ChatCloseConnectError> {
    let failed = |error: crate::control::ControlError| {
        if unanswered(&error) {
            ChatCloseConnectError::Unanswered(error.reason())
        } else {
            ChatCloseConnectError::Refused(error.reason())
        }
    };
    let refused = |reason: &str| Err(ChatCloseConnectError::Refused(reason.to_owned()));
    let chats = client.list_chats().map_err(failed)?;
    let live = chats.iter().find(|live| live.id == source.id);
    if live.is_some_and(|live| !same_conversation_hosted(source, live)) {
        return refused(CHAT_REPLACED);
    }
    let elsewhere = crate::chat::runs_elsewhere(source, &chats);
    if live.is_none()
        && let Some(elsewhere) = elsewhere
    {
        return Ok(ChatToStop::Elsewhere(elsewhere.clone()));
    }
    if let Some(asked_at) = asked_at {
        if elsewhere.is_some()
            || live.is_some_and(|live| launched_with(live) != launched_with(source))
        {
            return refused(CHAT_WENT_ON);
        }
        if let Some(live) = live {
            let snapshot = client.capture_chat_snapshot(live.clone()).map_err(failed)?;
            if messaged_since(&snapshot, asked_at) {
                return refused(CHAT_MESSAGED_SINCE);
            }
            if !snapshot.queued_messages.is_empty() {
                return refused(CHAT_HAS_QUEUE);
            }
        }
    }
    Ok(ChatToStop::Here(live.unwrap_or(source).clone()))
}

/// Whether `live`, hosted under `source`'s identity, is its conversation.
/// The provider may have named it since.
fn same_conversation_hosted(source: &crate::chat::Session, live: &crate::chat::Session) -> bool {
    live.launch.provider == source.launch.provider
        && source
            .launch
            .session_id
            .as_ref()
            .is_none_or(|id| live.launch.session_id.as_ref() == Some(id))
}

/// What `session` runs with, its account included, but not the listener a
/// daemon allocates for it.
fn launched_with(session: &crate::chat::Session) -> crate::model::LaunchRecipe {
    let mut session = session.clone();
    session.reset_owned_codex_listener();
    session.launch.recipe
}

/// Whether the reader sent `snapshot`'s chat a message after `asked_at`, from
/// any window or device. The daemon times messages by its own clock, so the
/// moment is placed on that.
fn messaged_since(snapshot: &crate::chat::Snapshot, asked_at: std::time::SystemTime) -> bool {
    let Ok(since) = asked_at.elapsed() else {
        // The clock went back, so nothing says which came first.
        return true;
    };
    let now = snapshot
        .sampled_at
        .or_else(crate::chat::now_ms)
        .unwrap_or_default();
    let asked_at = now.saturating_sub(u64::try_from(since.as_millis()).unwrap_or(u64::MAX));
    snapshot.items.iter().any(|item| {
        item.reader_message() && item.started_at.or(item.at).is_some_and(|at| at > asked_at)
    })
}

fn no_daemon_captured_close_result(source: &crate::chat::Session) -> Result<(), String> {
    if source.terminal.is_some()
        || source.owned_codex_listener.is_some()
        || source.native_continuity.retains_provider()
    {
        return Err(STOP_UNCONFIRMED.into());
    }
    Ok(())
}

fn close_captured_chat_with(
    client: &mut crate::control::ControlClient,
    source: &crate::chat::Session,
) -> Result<(), String> {
    let chats = client.list_chats().map_err(|error| error.to_string())?;
    let live = chats.iter().find(|live| live.id == source.id);
    if live.is_some_and(|live| live != source) {
        return Err(captured_chat_changed());
    }
    let mut agents = None;
    // Closing an open agent's conversation retires the agent and its pane,
    // which leaves Fresh no card to start in. Refuse before closing anything.
    if captured_open_agent(source, read_open_agents(&mut agents, client)?)? {
        return Err(agent_owned_conversation());
    }
    if live.is_some() {
        // The attachment must still be the captured descriptor after inventory
        // was read. In particular, never close an ID-only handle or derive a
        // paired terminal from a replacement occupying the same native ID.
        client
            .close_chat_with_snapshot(source.clone())
            .map_err(|error| error.reason())?;
        agents = None;
        if captured_open_agent(source, read_open_agents(&mut agents, client)?)? {
            return Err(agent_owned_conversation());
        }
    } else if may_have_retained_owner(source) || source.terminal.is_some() {
        // Actor absence is not a retained-owner or paired-terminal receipt.
        client
            .close_retained_chat(source.clone())
            .map_err(|error| error.reason())?;
    }
    Ok(())
}

fn captured_open_agent(
    source: &crate::chat::Session,
    agents: &[crate::agent_execution::Agent],
) -> Result<bool, String> {
    let mut bound = false;
    for agent in agents.iter().filter(|agent| !agent.closed) {
        if let Some(crate::agent_execution::HostedSession::Chat(session)) = &agent.session
            && session.id == source.id
        {
            if session != source {
                return Err(captured_chat_changed());
            }
            bound = true;
        }
    }
    Ok(bound)
}

fn agent_owned_conversation() -> String {
    "An agent runs this chat, so it can't start a new one in its place. Close it instead.".into()
}

fn captured_chat_changed() -> String {
    "The running chat isn't the one saved in this pane".into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenAgents {
    Keep,
    Retire,
    /// [`Self::Retire`], after a close that confirmed its provider stopped.
    RetireStopped,
    Spare,
}

impl OpenAgents {
    fn retires(self) -> bool {
        matches!(self, Self::Retire | Self::RetireStopped)
    }
}

fn close_sessions_with(
    endpoint: crate::device::DeviceEndpoint,
    sessions: Vec<CardKind>,
    open_agents: OpenAgents,
) -> Result<(), String> {
    if !sessions
        .iter()
        .any(|kind| matches!(kind, CardKind::Terminal(_) | CardKind::Chat(_)))
    {
        return Ok(());
    }
    let socket = endpoint.socket_path().map_err(|error| error.to_string())?;
    let Some(client) = connect(&socket)? else {
        return no_daemon_close_result(&sessions, open_agents);
    };
    close_sessions_through(client, &socket, &sessions, open_agents)
}

/// The process that the close of a conversation is about.
pub(in crate::app) struct Closing {
    session: crate::chat::Session,
    /// The process it was closed as, where the daemon had moved it on from
    /// there.
    moved_from: Option<crate::chat::Session>,
}

impl Closing {
    /// Whether it still runs, going by `live`. The daemon may have moved it to
    /// a process that nobody had seen when the close was asked for.
    pub(in crate::app) fn still_runs(&self, live: &[crate::chat::Session]) -> bool {
        live.iter().any(|live| live.id == self.session.id)
            || self
                .moved_from
                .as_ref()
                .is_some_and(|from| crate::chat::runs_elsewhere(from, live).is_some())
    }
}

/// Closes `session` on `client`, or the process its conversation went to where
/// it changed accounts by itself since the caller listed it.
pub(in crate::app) fn close_followed(
    client: &mut crate::control::ControlClient,
    socket: &std::path::Path,
    session: crate::chat::Session,
) -> (Closing, Result<(), crate::control::ControlError>) {
    let here = |session, closed| {
        let closing = Closing {
            session,
            moved_from: None,
        };
        (closing, closed)
    };
    let mut closed = client.close_chat(session.clone());
    // A conversation about to move is refused for now, before its next
    // process shows.
    let may_leave = match &closed {
        Ok(()) => return here(session, closed),
        Err(error) => matches!(
            error,
            crate::control::ControlError::Remote {
                retryable: true,
                ..
            }
        ),
    };
    // On a fresh connection: a failed request can leave this one out of step
    // with the daemon.
    let Some(fresh) = connect(socket).ok().flatten() else {
        return here(session, closed);
    };
    *client = fresh;
    let Ok(live) = client.list_chats() else {
        return here(session, closed);
    };
    match close_where_it_moved(client, &session, &live, may_leave) {
        Followed::There(closing, closed) => return (*closing, closed),
        // This close took the move back.
        Followed::Stayed => closed = client.close_chat(session.clone()),
        Followed::No => {}
    }
    here(session, closed)
}

/// What a close found where a conversation can have gone by itself.
enum Followed {
    /// The process it went to, and how closing that one ended.
    There(Box<Closing>, Result<(), crate::control::ControlError>),
    /// It was on its way, and runs where it did after all.
    Stayed,
    /// It went nowhere, so nothing was closed.
    No,
}

/// Closes the process the conversation of `session` went to when it changed
/// accounts by itself, or goes to now.
///
/// `live` and `may_leave` only tell whether to ask. A process of the same
/// conversation can also be one the reader opened elsewhere, or the original
/// of a switch that failed, which nobody closed: the daemon knows the moves it
/// made.
fn close_where_it_moved(
    client: &mut crate::control::ControlClient,
    session: &crate::chat::Session,
    live: &[crate::chat::Session],
    may_leave: bool,
) -> Followed {
    let next = crate::chat::runs_elsewhere(session, live).cloned();
    if next.is_none() && !may_leave {
        return Followed::No;
    }
    let listed = live.iter().any(|live| live.id == session.id);
    match client.close_moved_chat(session.id) {
        // It runs where it did, which this connection isn't attached to, or
        // nowhere. Any other refusal is about the process it went to.
        (
            Err(crate::control::ControlError::Remote {
                code, ref message, ..
            }),
            waited,
        ) if code == crate::terminal::ipc::ProtocolErrorCode::PermissionDenied
            || is_already_gone_close_error(message) =>
        {
            if waited && listed {
                Followed::Stayed
            } else {
                Followed::No
            }
        }
        (closed, _) => {
            let next = next.or_else(|| agents_process_of(session, client));
            let closing = Closing {
                session: next.unwrap_or_else(|| session.clone()),
                moved_from: Some(session.clone()),
            };
            Followed::There(Box::new(closing), closed)
        }
    }
}

/// The process of `session`'s conversation that an open agent is bound to. It
/// tells where a conversation went whose next process came and ended unseen.
fn agents_process_of(
    session: &crate::chat::Session,
    client: &mut crate::control::ControlClient,
) -> Option<crate::chat::Session> {
    let mut agents = None;
    let agents = read_open_agents(&mut agents, client).ok()?;
    let bound: Vec<_> = agents
        .iter()
        .filter_map(|agent| match &agent.session {
            Some(crate::agent_execution::HostedSession::Chat(bound)) => Some(bound.clone()),
            _ => None,
        })
        .collect();
    crate::chat::runs_elsewhere(session, &bound).cloned()
}

/// [`close_sessions_with`] on a connected `client`; `socket` reconnects when a
/// failed request leaves it out of step with the daemon.
fn close_sessions_through(
    mut client: crate::control::ControlClient,
    socket: &std::path::Path,
    sessions: &[CardKind],
    open_agents: OpenAgents,
) -> Result<(), String> {
    // Query live identities: a saved descriptor can predate an upgrade or handoff.
    let terminals = client.list().map_err(|error| error.to_string())?;
    let chats = client.list_chats().map_err(|error| error.to_string())?;
    let terminal_ids = channel_terminal_ids(sessions, &chats);
    // Read only once a conversation turns out not to be live, the state a
    // daemon stop leaves an open agent's conversation in.
    let mut agents = None;
    for kind in sessions {
        if let CardKind::Chat(session) = kind {
            let closing = match chats.iter().find(|live| live.id == session.id) {
                Some(live) => Some(close_followed(&mut client, socket, live.clone())),
                None => match close_where_it_moved(&mut client, session, &chats, false) {
                    Followed::There(closing, closed) => Some((*closing, closed)),
                    Followed::Stayed | Followed::No => None,
                },
            };
            let Some((closing, closed)) = closing else {
                if closes_unhosted(session, open_agents, &mut agents, &mut client)?
                    && let Err(error) = client.close_retained_chat(session.clone())
                {
                    let reason = error.reason();
                    if !retained_close_already_gone(
                        socket,
                        &mut client,
                        session,
                        open_agents,
                        &mut agents,
                        &reason,
                    )? {
                        return Err(reason);
                    }
                }
                continue;
            };
            let live = &closing.session;
            if closed.is_ok() && open_agents.retires() {
                // A reopened conversation that was given no work yet leaves
                // its agent stopped when it closes, for a later reopening to
                // take over. Closing it for good retires that agent too, read
                // afresh since the close may already have retired it.
                agents = None;
                if bound_to_open_agent(live, read_open_agents(&mut agents, &mut client)?)
                    && let Err(error) = client.close_retained_chat(live.clone())
                {
                    let reason = error.reason();
                    if !retained_close_already_gone(
                        socket,
                        &mut client,
                        live,
                        open_agents,
                        &mut agents,
                        &reason,
                    )? {
                        return Err(reason);
                    }
                }
            }
            if let Err(error) = closed {
                // Another window or a natural exit can win this race.
                // Only a fresh inventory may turn a close error into success,
                // read on a fresh connection: a failed request can leave this
                // one out of step with the daemon.
                let Some(fresh) = connect(socket)? else {
                    return if may_have_retained_owner(live) {
                        Err(error.reason())
                    } else {
                        no_daemon_close_result(sessions, open_agents)
                    };
                };
                client = fresh;
                if closing.still_runs(&client.list_chats().map_err(|error| error.to_string())?) {
                    return Err(error.reason());
                }
                if closes_unhosted(live, open_agents, &mut agents, &mut client)?
                    // Disappearance from actor inventory can mean retained
                    // ownership, not process exit. Demand its close receipt.
                    && let Err(retained_error) = client.close_retained_chat(live.clone())
                {
                    let reason = retained_error.reason();
                    if !retained_close_already_gone(
                        socket,
                        &mut client,
                        live,
                        open_agents,
                        &mut agents,
                        &reason,
                    )? {
                        return Err(reason);
                    }
                }
            }
        }
    }
    for terminal in terminals {
        if !channel_terminal_needs_close(&terminal.session, &terminal_ids) {
            continue;
        }
        let result = client
            .close_terminal_checked(terminal.session.id, true)
            .map_err(|error| error.to_string())
            .and_then(|outcome| match outcome {
                crate::terminal::ipc::TerminalCloseResult::Closed => Ok(()),
                other => Err(format!(
                    "Channel terminal could not be closed: {}",
                    super::project_ui::terminal_close_refusal(other)
                )),
            });
        if let Err(error) = result {
            let Some(fresh) = connect(socket)? else {
                return no_daemon_close_result(sessions, open_agents);
            };
            client = fresh;
            let still_running = client
                .list()
                .map_err(|error| error.to_string())?
                .iter()
                .any(|live| {
                    live.session.id == terminal.session.id
                        && channel_terminal_needs_close(&live.session, &terminal_ids)
                });
            if still_running {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn is_already_gone_close_error(reason: &str) -> bool {
    let lower = reason.to_lowercase();
    [
        "not found",
        "no such",
        "already closed",
        "already retired",
        "already exited",
        "not hosted",
        "does not exist",
        "no longer exists",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Confirms on a fresh daemon connection whether a retained-close failure only
/// reported an already-dead/unhosted/retired conversation.
fn retained_close_already_gone(
    socket: &std::path::Path,
    client: &mut crate::control::ControlClient,
    session: &crate::chat::Session,
    open_agents: OpenAgents,
    agents: &mut Option<Vec<crate::agent_execution::Agent>>,
    reason: &str,
) -> Result<bool, String> {
    if !is_already_gone_close_error(reason) {
        return Ok(false);
    }
    let Some(fresh) = connect(socket)? else {
        return Ok(false);
    };
    *client = fresh;
    if client
        .list_chats()
        .map_err(|error| error.to_string())?
        .iter()
        .any(|chat| chat.id == session.id)
    {
        return Ok(false);
    }
    if open_agents.retires() {
        *agents = None;
        if bound_to_open_agent(session, read_open_agents(agents, client)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a conversation no actor hosts needs the daemon's retained close.
/// A retained owner may still hold it, and closing for good also retires an
/// open agent that runs as it. That close always retires such an agent, so a
/// give-up that spares agents leaves the conversation to the agent.
///
/// A retained Claude conversation's helper is asked about only when the
/// conversation is closed for good. Giving up a start or an account switch
/// says nothing of its agent, which the same request would end.
fn closes_unhosted(
    session: &crate::chat::Session,
    open_agents: OpenAgents,
    agents: &mut Option<Vec<crate::agent_execution::Agent>>,
    client: &mut crate::control::ControlClient,
) -> Result<bool, String> {
    let retained = match open_agents {
        OpenAgents::Retire => may_have_retained_owner(session),
        OpenAgents::Keep | OpenAgents::RetireStopped | OpenAgents::Spare => {
            may_have_retained_owner(session) && !session.native_continuity.is_retained_actor()
        }
    };
    Ok(match open_agents {
        OpenAgents::Keep => retained,
        OpenAgents::Spare => {
            retained && !bound_to_open_agent(session, read_open_agents(agents, client)?)
        }
        OpenAgents::Retire | OpenAgents::RetireStopped => {
            retained || bound_to_open_agent(session, read_open_agents(agents, client)?)
        }
    })
}

/// Whether a process that outlives the daemon may still run `session`, so
/// that its absence from the daemon's inventory doesn't show it stopped.
fn may_have_retained_owner(session: &crate::chat::Session) -> bool {
    session.owned_codex_listener.is_some() || session.native_continuity.retains_provider()
}

/// The registry's open agents, read on first use.
fn read_open_agents<'a>(
    agents: &'a mut Option<Vec<crate::agent_execution::Agent>>,
    client: &mut crate::control::ControlClient,
) -> Result<&'a [crate::agent_execution::Agent], String> {
    if agents.is_none() {
        let (_, open_agents) = client
            .read_workspace_agents()
            .map_err(|error| error.to_string())?;
        *agents = Some(
            open_agents
                .into_iter()
                .filter(|agent| !agent.closed)
                .collect(),
        );
    }
    Ok(agents.as_deref().unwrap_or_default())
}

/// Whether an open agent still runs as this conversation, which the daemon
/// finds by the conversation's identity when it retires the agent.
fn bound_to_open_agent(
    session: &crate::chat::Session,
    agents: &[crate::agent_execution::Agent],
) -> bool {
    agents.iter().any(|agent| {
        !agent.closed
            && matches!(
                &agent.session,
                Some(crate::agent_execution::HostedSession::Chat(bound)) if bound.id == session.id
            )
    })
}

fn no_daemon_close_result(sessions: &[CardKind], open_agents: OpenAgents) -> Result<(), String> {
    let unconfirmed = |session: &crate::chat::Session| {
        may_have_retained_owner(session)
            && !(open_agents == OpenAgents::RetireStopped
                && session.native_continuity.is_retained_actor())
    };
    if sessions
        .iter()
        .any(|kind| matches!(kind, CardKind::Chat(session) if unconfirmed(session)))
    {
        Err(STOP_UNCONFIRMED.into())
    } else {
        Ok(())
    }
}

/// A connection to the daemon, or `None` when no daemon is running. Retained
/// native owners can outlive it, so callers must not treat this as their exit.
fn connect(socket: &std::path::Path) -> Result<Option<crate::control::ControlClient>, String> {
    try_connect(socket).map_err(|error| cannot_close_sessions(&error))
}

fn cannot_close_sessions(error: &crate::control::ControlError) -> String {
    format!("Cannot reach the background service to close its chats and terminals: {error}")
}

fn try_connect(
    socket: &std::path::Path,
) -> Result<Option<crate::control::ControlClient>, crate::control::ControlError> {
    match crate::control::ControlClient::connect(socket) {
        Ok(client) => Ok(Some(client)),
        Err(crate::control::ControlError::Connect(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn channel_terminal_ids(
    sessions: &[CardKind],
    chats: &[crate::chat::Session],
) -> HashSet<crate::model::TerminalId> {
    sessions
        .iter()
        .filter_map(|kind| match kind {
            CardKind::Terminal(session) => Some(session.id),
            // Codex retains its source PTY when converted to a native chat.
            // Close it after the actor, even if the actor has already exited.
            CardKind::Chat(session) => chats
                .iter()
                .find(|live| live.id == session.id)
                .unwrap_or(session)
                .terminal
                .as_ref()
                .map(|terminal| terminal.id),
            _ => None,
        })
        .collect()
}

fn channel_terminal_needs_close(
    session: &crate::model::TerminalSession,
    ids: &HashSet<crate::model::TerminalId>,
) -> bool {
    ids.contains(&session.id)
        && !matches!(
            session.continuity,
            crate::model::TerminalContinuity::Exited { .. }
                | crate::model::TerminalContinuity::RelaunchAvailable {
                    last_exit: Some(_),
                    ..
                }
        )
}

#[derive(Debug, Clone)]
pub enum Action {
    Create(ProjectId),
    Open(ChannelId),
    /// Deletes an empty channel immediately; live sessions require confirmation.
    Delete(ChannelId),
    /// Always asks first, even for an empty channel: a stray keystroke on a
    /// focused row must never delete it outright.
    RequestDelete(ChannelId),
    ConfirmDelete,
    Dismiss,
    SessionsClosed(ChannelId, uuid::Uuid, Result<(), String>),
    RetryDelete(ChannelId, Instant),
    /// Runs a deletion that failed again, from the channel's row.
    RetryFailed(ChannelId),
    /// Keeps a channel whose deletion failed; its row stops asking.
    DismissFailed(ChannelId),
    ReopenTimedOut(ChannelId, std::time::Instant),
    /// Retires the emptied channels whose views have already settled, once
    /// the closes that emptied them have landed. A pane that never reached
    /// its shared view, such as an unsent conversation, publishes no view
    /// edit whose answer would otherwise do this.
    SettleRetirements,
}

impl Action {
    /// Whether this action is a dialog answer or an asynchronous completion.
    ///
    /// Everything else a channel can be asked to do is a navigation command
    /// and stands down behind any modal; refusing the dialog's own answers
    /// would strand it with no way out.
    pub fn answers_own_dialog(&self) -> bool {
        matches!(
            self,
            Self::ConfirmDelete
                | Self::Dismiss
                | Self::SessionsClosed(..)
                | Self::RetryDelete(..)
                | Self::ReopenTimedOut(..)
                | Self::SettleRetirements
        )
    }
}

/// What made an empty channel a candidate for retirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Retirement {
    /// Its last card closed here, which was the person's own act.
    Closed,
    /// It was left empty, found by the startup sweep, or created for a
    /// move that failed. A manual name keeps it.
    Unattended,
}

/// This window's changes to one channel's name that the registry has not
/// answered yet.
#[derive(Debug, Default)]
struct Retitles {
    /// How many are queued or sent without a receipt or a refusal. An entry
    /// lasts only while this is above zero.
    unanswered: usize,
    /// Whether the latest of them gave a name, rather than clearing it.
    gives_name: bool,
}

/// The pending deletion, held while its confirmation is on screen.
#[derive(Debug, Default)]
pub struct State {
    dialog: Option<Deletion>,
    /// When a channel row's loop mark would next say something else with no
    /// word from the provider: a run comes due, or the work lapses. The rows
    /// are projected again then.
    pub(super) schedule_changes_at: Option<u64>,
    /// The same for the rows outside the channels; see
    /// [`Cagents::refresh_chat_rows`].
    pub(super) row_schedule_changes_at: Option<u64>,
    /// A confirmed deletion waiting while the user saves or discards the
    /// unsaved editors it named, with the consent they gave.
    resolving: Option<(ChannelId, Consent)>,
    /// Deletions under way. Each runs behind its channel's row rather than a
    /// dialog, so the rest of the window stays usable meanwhile.
    deleting: HashMap<ChannelId, PendingDeletion>,
    /// Exact local targets retained until the matching close worker completes.
    closing: HashMap<ChannelId, ChannelCloseAttempt>,
    /// Deletions that failed, with why, until retried or declined.
    failed: HashMap<ChannelId, String>,
    /// Registry-removed channels still waiting for a local editor or move.
    deferred_project_deletions: HashSet<ChannelId>,
    /// Channels this window has deleted.
    ///
    /// A window is not sent the echo of its own edits, so its cached copy of
    /// the shared model keeps naming a channel it deleted until the next full
    /// read, and a read can be older than the deletion. Either would adopt the
    /// channel straight back. An identity is never reused, so remembering it
    /// for the life of the window is exact.
    deleted: HashSet<ChannelId>,
    /// Open panes discarded with a deleted channel have no normal close
    /// history, and the registry also removes their channel view. Keep their
    /// known destination so the saved picker cannot file them into whichever
    /// channel happens to be selected later. Pane identities are not reused.
    pub(super) deleted_cards: HashSet<CardId>,
    /// Channels this window closed the last card of, as they were then, so a
    /// card reopened from one can bring it back after it retires. Explicit
    /// deletion forgets the channel; only automatic retirement is undone.
    emptied: Vec<EmptiedChannel>,
    /// The channel each retired one was revived as. A retired identity is
    /// never reused, so a revival is a new channel, and every other card
    /// closed in the old one follows it there.
    revived: HashMap<ChannelId, ChannelId>,
    /// Automatic names to give back to channels a closed card returned to.
    /// The registry forgets an automatic name when a channel's conversation
    /// leaves, and a conversation that comes back as a new card does not
    /// reclaim it until it reports a name of its own, which one that fails
    /// to reconnect never does.
    names: HashMap<ChannelId, (String, crate::model::ChannelTitleSource)>,
    /// The names agents gave channels, as the registry holds them. A
    /// person's name hides one, which clearing it shows again.
    pub(super) agent_names: HashMap<ChannelId, String>,
    /// This window's changes to a channel's name that the registry has not
    /// answered yet. While the latest of them gives a name, a model sent
    /// before it still shows the old title, so the channel counts as named
    /// regardless. Once the registry has answered it, the registry's title
    /// alone says whether the channel is named, so a name another window
    /// clears is cleared here too (#3403).
    retitles: HashMap<ChannelId, Retitles>,
    reopening: HashMap<ChannelId, PendingReopen>,
    deferred_writes: HashMap<ChannelId, DeferredChannelWrite>,
    deferred_titles: HashMap<CardId, DeferredChannelTitle>,
    /// The numbers that tell apart a project's channels that took the same
    /// title from their conversations.
    same_names: super::same_names::SameNames<ProjectId, ChannelId>,
    /// Emptied channels waiting for their view publication to settle, by the
    /// incarnation the close saw, with what made each a candidate. The
    /// registry checks that incarnation and the settled view revision before
    /// it retires one.
    pub(super) retire_candidates: HashMap<crate::workspace_model::ChannelIncarnation, Retirement>,
    /// Retirements sent to the registry, with the view revision each expects
    /// and when it was sent. The registry applies edits in order, so a pane
    /// published into one of these channels before the answer arrives would
    /// land after it retired.
    pub(super) retiring: HashMap<ChannelId, (u64, std::time::Instant)>,
    /// Where the one sweep for channels emptied while nobody watched stands.
    pub(super) sweep: Sweep,
    /// Whether a complete model or a worktree listing arrived since this
    /// window last moved its strip-only panes into channels.
    pub(in crate::app) strip_adoption_pending: bool,
    /// The strip this window still shows although the pane it was on moved
    /// into a channel, because that channel doesn't list it yet, or a dialog
    /// or a save kept the window from going there. Tried again as the
    /// workspace changes.
    pub(in crate::app) strip_left: Option<super::pane_follow::ShownStrip>,
    /// The strip panes last moved into a channel for a pane opened beside
    /// them, while the daemon has yet to answer for that pane. They go back if
    /// it refuses.
    pub(in crate::app) strip_move: Option<super::shared_views::StripMove>,
    /// The channels asked of the daemon for panes in no channel, by checkout.
    pub(super) strip_channels: HashMap<(ProjectId, Option<PathBuf>), StripChannel>,
    /// Panes a strip's view still listed once its registry had answered. The
    /// daemon had moved what it could, so they are not asked about again.
    pub(super) strip_panes_settled: HashSet<(uuid::Uuid, CardId)>,
    pub(in crate::app) pending_worktree_owners: Option<worktree_ui::PassiveOwnerRead>,
    pub(super) superseded_worktree_owners: Option<u64>,
    pub(super) queued_worktree_owners: Option<worktree_ui::PassiveOwnerSelection>,
    pub(super) queued_background_worktree_owners: bool,
    /// Projects of worktrees already retired when the window loaded. Their
    /// rows are gone, but older window-only panes can still be filed there.
    pub(in crate::app) retired_worktree_projects: HashMap<PathBuf, ProjectId>,
    /// The branch each worktree this window has listed was on, by folder, so
    /// a channel whose worktree is removed can recreate it on that branch:
    /// once Git forgets the worktree, nothing else records it.
    pub(in crate::app) known_branches: HashMap<PathBuf, String>,
    /// Held channels whose Retry sharing was just chosen. They show as
    /// retrying for a moment even when the check answers at once, so a
    /// retry that fails the same way is still seen to have happened.
    pub(in crate::app) retrying_checkouts: HashSet<ChannelId>,
    /// Held channels whose banner shows why sharing failed, in technical
    /// terms.
    pub(in crate::app) checkout_details_open: HashSet<ChannelId>,
    /// Structural cache populated by full sidebar channel refreshes so
    /// single-card status changes (`Projection::SidebarStatus`) can patch only
    /// the affected channel and project row in O(1) without scanning all cards.
    sidebar_cache: SidebarChannelsCache,
}

#[derive(Debug, Clone, Copy)]
struct ChannelSlot {
    project_index: usize,
    row_index: usize,
    durable_index: usize,
}

#[derive(Debug, Default)]
struct SidebarChannelsCache {
    durable_source: std::sync::Weak<WorkspaceState>,
    projects_revision: u64,
    project_worktrees_revs: Vec<(ProjectId, u64, usize)>,
    registry: uuid::Uuid,
    allow_previews: bool,
    among_bots: bool,
    active_channel: Option<ChannelId>,
    strip_generation: u64,
    has_bots: bool,
    has_unlisted_channels: bool,
    card_channels: HashMap<CardId, Vec<ChannelSlot>>,
    open_chats: Vec<CardId>,
    conversation_channel_project: HashMap<TerminalId, Option<ProjectId>>,
    shared_session_cards: HashSet<CardId>,
    channel_schedule_changes_at: HashMap<ChannelId, u64>,
    row_schedule_changes_at_by_row: BTreeMap<sidebar::ChatRow, u64>,
    rows_populated: bool,
    project_chat_cards: Option<HashMap<ProjectId, Vec<CardId>>>,
}

/// The startup sweep waits for this window's restore to verify what it saved,
/// then runs once the registry is joined.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sweep {
    #[default]
    Waiting,
    Ready,
    Done,
}

/// Bound a deferred reopen's wait without assuming the retirement was refused.
const RETIREMENT_ANSWERED: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug)]
struct PendingReopen {
    home: crate::workspace_model::ChannelIncarnation,
    sent: std::time::Instant,
    intents: Vec<Reopen>,
    retirement_answered: bool,
}

#[derive(Debug)]
enum DeferredChannelWrite {
    CloseAccepted(uuid::Uuid),
    WaitingToClose {
        target: DeferredChannelDeletion,
        deadline: Instant,
    },
    EditorsResolved(DeferredChannelDeletion),
}

#[derive(Debug)]
struct DeferredChannelDeletion {
    registry: uuid::Uuid,
    ordinal: Option<u32>,
    project: ProjectId,
    consent: Consent,
}

#[derive(Debug)]
struct DeferredChannelTitle {
    home: crate::workspace_model::ChannelIncarnation,
    source: CardKind,
    title: String,
    title_source: crate::model::ChannelTitleSource,
}

#[derive(Debug)]
pub(super) enum Reopen {
    Conversation {
        entry: Box<crate::persistence::SavedConversation>,
        generation: u64,
        replace: Option<CardId>,
        read_history: bool,
    },
    Pane(CardId),
}

impl Reopen {
    fn card(&self) -> CardId {
        match self {
            Self::Conversation { entry, .. } => entry.card,
            Self::Pane(card) => *card,
        }
    }
}

/// What a channel was when its last card closed: enough to recreate it as the
/// user knew it, under its own name and in its own project.
#[derive(Debug, Clone)]
struct EmptiedChannel {
    id: ChannelId,
    project_id: ProjectId,
    title: String,
    title_source: crate::model::ChannelTitleSource,
    checkout: Option<PathBuf>,
}

/// As many emptied channels as there are recently closed cards to reopen.
const EMPTIED_CHANNELS: usize = 32;

/// Where a closed card was when it closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClosedCardHome {
    /// A channel that still exists and can take the card back.
    Channel(ChannelId),
    /// The registry must decide whether the original identity survives before
    /// another pane can be published into it.
    Pending(ChannelId),
    /// A channel that retired when its last card closed, which reopening the
    /// card recreates.
    Retired(ChannelId),
    /// A worktree or folder strip, or a channel that is gone for good.
    Strip,
}

#[derive(Debug)]
struct PendingDeletion {
    deadline: Instant,
    requested_here: bool,
    /// Nothing of the channel's is left to close, and the registry was asked
    /// to delete it. Its answer finishes the deletion or ends it.
    asked: bool,
    /// The [ways](LeavingBy::mark) of leaving the person chose although this
    /// may not happen then.
    given_up: u8,
    /// Panes a view dropped meanwhile that hold something unsent. Nobody was
    /// told, as the deletion closes them and says what it keeps.
    kept_here: Vec<CardId>,
    /// The registry that deleted it, and at which sequence.
    accepted: Option<(uuid::Uuid, u64)>,
}

#[derive(Debug)]
struct ChannelCloseAttempt {
    operation: uuid::Uuid,
    registry: uuid::Uuid,
    project: ProjectId,
    members: Vec<CardId>,
    inactive: Vec<CardId>,
    panes: Vec<CapturedPane>,
}

/// A pane as it was when its channel's sessions began to close.
#[derive(Debug)]
struct CapturedPane {
    card: CardId,
    kind: CardKind,
    /// What the registry listed the pane as, if it did. It leaves out what
    /// belongs to one window, and can lag behind `kind`.
    shared: Option<CardKind>,
}

impl CapturedPane {
    /// Whether `current` is still what the pane showed, here or in the
    /// registry.
    fn still_shows(&self, current: &CardKind) -> bool {
        closed_channel_source_matches(&self.kind, current)
            || self
                .shared
                .as_ref()
                .is_some_and(|shared| closed_channel_source_matches(shared, current))
    }
}

/// One question to the daemon: which channel takes a checkout's panes.
#[derive(Debug)]
pub(super) struct StripChannel {
    /// The registry asked. An answer from another one says nothing.
    registry: uuid::Uuid,
    request: ChannelId,
    /// `Some(None)` when the daemon named none.
    answer: Option<Option<ChannelId>>,
}

/// Why a channel leaves this window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Removal {
    /// The person deleted it here.
    Here,
    /// The person deleted it, or its project, in another window.
    Elsewhere,
    /// cagents removed it because it was empty.
    Unused,
    /// The registry no longer lists it, and doesn't say why.
    Missing,
}

impl Removal {
    /// The reason recorded with the panes that close with the channel.
    pub(in crate::app) fn reason(self) -> &'static str {
        match self {
            Self::Here | Self::Elsewhere => "channel deleted by user",
            Self::Unused => "empty channel removed by cagents",
            Self::Missing => "channel no longer exists",
        }
    }
}

/// Panes that stay open when their channel goes, each with the channel here
/// that takes it, if one does.
pub(in crate::app) type OutlivingPanes = Vec<(CardId, Option<ChannelId>)>;

/// Where the workspace goes once a retired channel's cards are gone.
enum ChannelLanding {
    /// The channel wasn't on screen and left nothing in the strip that is.
    Unmoved,
    /// The channel was on screen; the workspace moved to the selection.
    Selected(Task<Message>),
    /// A utility pane it was visiting now belongs in the worktree strip on
    /// screen, which was built without it.
    FreedUtility,
}

fn closed_terminal_source_matches(
    before: &crate::model::TerminalSession,
    current: &crate::model::TerminalSession,
) -> bool {
    if !before.same_terminal(current) {
        return false;
    }
    if before.continuity == current.continuity {
        return true;
    }
    terminal_ended(current)
        && !matches!(
            &current.continuity,
            TerminalContinuity::RelaunchAvailable { recipe, .. } if recipe != &before.launch
        )
}

fn closed_chat_source_matches(
    before: &crate::chat::Session,
    current: &crate::chat::Session,
) -> bool {
    if before == current {
        return true;
    }
    if before.id != current.id
        || before.launch.provider != current.launch.provider
        || before.launch.recipe != current.launch.recipe
    {
        return false;
    }
    // A recorded session ID arriving during teardown is benign; replacing an
    // already-recorded conversation with a different one is not.
    if before.launch.session_id.is_some() && before.launch.session_id != current.launch.session_id {
        return false;
    }
    // Only monotone teardown transitions are benign: never allow a newly
    // attached/promoted owner proof, listener, or durable continuity to hide
    // behind a stale close receipt.
    let proof_ok = current.proof.is_none() || current.proof == before.proof;
    let listener_ok = current.owned_codex_listener.is_none()
        || current.owned_codex_listener == before.owned_codex_listener;
    let continuity_ok = current.native_continuity == before.native_continuity
        || current.native_continuity == crate::chat::NativeContinuity::ReconnectOnly;
    if !proof_ok || !listener_ok || !continuity_ok {
        return false;
    }
    match (&before.terminal, &current.terminal) {
        (None, None) | (Some(_), None) => true,
        (Some(before_terminal), Some(current_terminal)) => {
            closed_terminal_source_matches(before_terminal, current_terminal)
        }
        (None, Some(_)) => false,
    }
}

// Closing a terminal or chat may publish its ended or downgraded projection
// before the worker's completion. Allow benign teardown churn for the exact
// same session identity, but never a different session, launch, replacement
// conversation, or moved pane. Any other pane has nothing to stop: where a page
// is scrolled or which file is open is not a change to what is deleted, and
// unsaved editors are asked about on their own.
fn closed_channel_source_matches(before: &CardKind, current: &CardKind) -> bool {
    if before == current {
        return true;
    }
    match (before, current) {
        (CardKind::Terminal(before), CardKind::Terminal(current)) => {
            closed_terminal_source_matches(before, current)
        }
        (CardKind::Chat(before), CardKind::Chat(current)) => {
            closed_chat_source_matches(before, current)
        }
        (CardKind::Browser(before), CardKind::Browser(current)) => before.id == current.id,
        _ => PaneSource::of(before) == PaneSource::of(current),
    }
}

/// What a pane is a view of, as far as deleting it is concerned: a pane that
/// starts showing another session is not the pane the user agreed to close.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PaneSource {
    Terminal(crate::model::TerminalId),
    Chat(crate::model::TerminalId),
    Other(std::mem::Discriminant<CardKind>),
}

impl PaneSource {
    fn of(kind: &CardKind) -> Self {
        match kind {
            // Recovery can give a terminal a new identity while it stays the
            // same shell; its origin is what stays fixed.
            CardKind::Terminal(session) => {
                Self::Terminal(session.recovery_origin.unwrap_or(session.id))
            }
            CardKind::Chat(session) => Self::Chat(session.id),
            other => Self::Other(std::mem::discriminant(other)),
        }
    }
}

/// Everything deleting a channel would close or lose, as the user was shown
/// it. A deletion only goes ahead while this still covers the channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Consent {
    /// The channel's open panes, by identity, with what each shows. Their
    /// order is presentation, not part of what is deleted.
    panes: Vec<(CardId, PaneSource)>,
    /// Open chats and terminals among them.
    conversations: usize,
    /// Editors whose work exists nowhere else yet, by the name shown for them.
    pub(super) unsaved: Vec<(CardId, String)>,
}

impl Consent {
    /// The chats deleting stops and closes.
    pub(super) fn chats(&self) -> usize {
        self.showing(|source| matches!(source, PaneSource::Chat(_)))
    }

    /// The terminals deleting stops and closes.
    pub(super) fn terminals(&self) -> usize {
        self.showing(|source| matches!(source, PaneSource::Terminal(_)))
    }

    fn showing(&self, wanted: fn(&PaneSource) -> bool) -> usize {
        self.panes
            .iter()
            .filter(|(_, source)| wanted(source))
            .count()
    }

    /// The agents among its panes that `state` shows in the middle of what
    /// they were asked, waiting for the person or their own background work
    /// included. Read as the confirmation is drawn:
    /// one can start or finish while it is open.
    pub(super) fn working_agents(&self, state: &crate::sidebar::SidebarState) -> Vec<CardId> {
        self.panes
            .iter()
            .map(|(card, _)| *card)
            .filter(|card| {
                state
                    .card_activity(*card)
                    .is_some_and(|activity| activity.state.is_unfinished())
            })
            .collect()
    }

    /// Whether deleting the channel as it is now loses nothing beyond what
    /// this consent named: the same panes showing the same sources, and no
    /// unsaved editor it did not list.
    pub(super) fn covers(&self, current: &Self) -> bool {
        self.panes == current.panes
            && current
                .unsaved
                .iter()
                .all(|(card, _)| self.unsaved.iter().any(|(named, _)| named == card))
    }
}

const QUESTION: super::dialog_ui::Question = super::dialog_ui::Question::DeleteChannel;

fn cancel_id() -> widget::Id {
    widget::Id::new("dialog.channel.close")
}

fn confirm_id() -> widget::Id {
    widget::Id::new("dialog.channel.confirm")
}

#[derive(Debug, Clone)]
struct Deletion {
    channel: ChannelId,
    title: String,
    /// What the dialog names, fixed when it opened. Confirming deletes no
    /// more than this.
    consent: Consent,
    /// The channel changed after the dialog was first shown; this is the
    /// fresh account of it.
    changed: bool,
    /// Why the last deletion of this channel failed, when the dialog is
    /// opened again after it. Confirming retries it.
    failure: Option<String>,
    /// What deleting leaves alone, for a channel working in a worktree.
    kept: Option<String>,
}

impl State {
    /// When any row's loop mark, a channel's or another, would next say
    /// something else by itself.
    pub(super) fn schedules_change_at(&self) -> Option<u64> {
        match (self.schedule_changes_at, self.row_schedule_changes_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The channels whose last change failed, for the projection check.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        super::projection_oracle::sorted_entries(&self.failed)
    }

    pub fn modal_open(&self) -> bool {
        self.dialog.is_some()
    }

    fn row_deletion(&self, id: ChannelId) -> Option<crate::sidebar::RowDeletion> {
        if self.deleting.contains_key(&id) {
            return Some(crate::sidebar::RowDeletion::Deleting);
        }
        self.failed
            .get(&id)
            .map(|reason| crate::sidebar::RowDeletion::Failed {
                reason: reason.as_str().into(),
                can_keep: !self.was_deleted(id),
                review: false,
            })
    }

    #[cfg(test)]
    pub(super) fn close_operation(&self, id: ChannelId) -> uuid::Uuid {
        self.closing
            .get(&id)
            .expect("channel close worker")
            .operation
    }

    pub(super) fn is_deleting(&self, id: ChannelId) -> bool {
        self.deleting.contains_key(&id)
    }

    /// Whether deleting channel `id` is closing its sessions, rather than
    /// waiting for one still starting.
    #[cfg(test)]
    pub(super) fn closing_sessions(&self, id: ChannelId) -> bool {
        self.closing.contains_key(&id)
    }

    /// Whether any channel deletion still has something to do here. One that
    /// only waits for the registry's answer holds nothing up, since an
    /// unreachable registry would keep it waiting; closing the window says
    /// that it would be lost.
    pub(super) fn deletion_running(&self) -> bool {
        self.deleting.values().any(|deletion| !deletion.asked)
    }

    /// Whether `leaving` keeps a channel from being deleted that the person
    /// hasn't given up, one that is held until the workspace is back included.
    pub(super) fn deletion_lost_by(&self, leaving: LeavingBy) -> bool {
        self.deleting
            .values()
            .any(|deletion| !deletion.asked && deletion.given_up & leaving.mark() == 0)
    }

    /// The channels whose last deletion failed.
    pub(super) fn failed_deletions(&self) -> impl Iterator<Item = ChannelId> + '_ {
        self.failed.keys().copied()
    }

    pub(super) fn give_up_deletions(&mut self, leaving: LeavingBy) {
        for deletion in self.deleting.values_mut() {
            deletion.given_up |= leaving.mark();
        }
    }

    pub(super) fn keep_deletions(&mut self, leaving: LeavingBy) {
        for deletion in self.deleting.values_mut() {
            deletion.given_up &= !leaving.mark();
        }
    }

    /// Whether the person is deleting `id` in this window.
    pub(super) fn deletion_requested_here(&self, id: ChannelId) -> bool {
        self.deleting
            .get(&id)
            .is_some_and(|deletion| deletion.requested_here)
    }

    /// Whether the registry has yet to answer this window's deletion of `id`.
    fn deletion_asked(&self, id: ChannelId) -> bool {
        self.deleting
            .get(&id)
            .is_some_and(|deletion| deletion.asked)
    }

    /// Whether a deletion is under way or failed. A complete reconciliation
    /// leaves such a channel's shared rows alone, so the first one after it
    /// settles absorbs them.
    pub(super) fn deletion_unsettled(&self) -> bool {
        !self.deleting.is_empty() || !self.failed.is_empty()
    }

    pub(super) fn was_deleted(&self, id: ChannelId) -> bool {
        self.deleted.contains(&id)
    }
}

impl Cagents {
    /// Utility panes and closed chats do not own the channel conversation name.
    pub(super) fn channel_primary_chat(&self, channel: &ProjectChannel) -> Option<CardId> {
        channel
            .cards
            .iter()
            .copied()
            .find(|id| self.is_open_chat(*id))
    }

    /// Whether an agent in a terminal left of `chat` names `channel` before it.
    pub(super) fn agent_leads(&self, channel: &ProjectChannel, chat: CardId) -> bool {
        channel
            .cards
            .iter()
            .take_while(|id| **id != chat)
            .any(|id| {
                self.card_state(*id).is_some_and(|card| {
                    card.existence.is_open()
                        && matches!(&card.kind, CardKind::Terminal(session)
                            if self.sidebar_state.card_activity(*id).is_some()
                                || (crate::agent_execution::console_agent(&session.launch)
                                    .is_some()
                                    && super::standing::terminal_occupied(session)))
                })
            })
    }

    pub(super) fn is_open_chat(&self, card: CardId) -> bool {
        self.card_state(card)
            .is_some_and(|card| card.existence.is_open() && matches!(card.kind, CardKind::Chat(_)))
    }

    /// The conversation that opening channel `id` goes to instead of `front`:
    /// a pane that holds no conversation of its own, as a shell, a page or a
    /// sign-in does. `None` where `front` is a conversation, or the channel
    /// shows none.
    fn chat_behind(&self, id: ChannelId, front: Option<CardId>) -> Option<CardId> {
        let front = front?;
        let state = self.card_state(front)?;
        let converses = match &state.kind {
            CardKind::Chat(_) => true,
            CardKind::Terminal(_) if self.card_signs_in_to(front).is_some() => false,
            // An agent the reader started in a shell is one too.
            CardKind::Terminal(session) => {
                crate::agent::Provider::recognize_launch(&session.launch).is_some()
                    || self.sidebar_state.card_activity(front).is_some()
            }
            _ => false,
        };
        if converses {
            return None;
        }
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let there = |chat: &CardId| self.workspace.shown().any(|card| card == *chat);
        // The one they came from, which needn't be the channel's first.
        let came_from = self
            .workspace
            .arrived_from(front)
            .filter(|card| self.is_chat_card(*card));
        [self.sign_in_origin_chat(front), came_from]
            .into_iter()
            .flatten()
            .find(|chat| channel.cards.contains(chat))
            .or_else(|| self.channel_primary_chat(channel))
            .filter(there)
    }

    /// Has channel `id` open on its conversation rather than on a finished
    /// sign-in left in front of it, which is an errand and not where the
    /// reader was. One still running is what they come back to.
    pub(super) fn set_aside_sign_in(&mut self, id: ChannelId) {
        let Some(index) = self
            .durable
            .channels
            .iter()
            .position(|channel| channel.id == id)
        else {
            return;
        };
        let channel = &self.durable.channels[index];
        let Some(sign_in) = channel.focused.filter(|card| {
            self.card_signs_in_service(*card).is_some() && self.ended_terminal(*card).is_some()
        }) else {
            return;
        };
        let chat = self
            .sign_in_started_in(sign_in)
            .filter(|chat| channel.cards.contains(chat) && self.is_chat_card(*chat))
            .or_else(|| self.channel_primary_chat(channel));
        if let Some(chat) = chat {
            Arc::make_mut(&mut self.durable).channels[index].focused = Some(chat);
        }
    }

    /// Shows channel `id` with a default pane when it holds none, recording
    /// the switch as `change`. Only a newly created channel is known to be
    /// empty before its shared view loads.
    fn show_channel_with_default(
        &mut self,
        id: ChannelId,
        created: bool,
        intent: TerminalStartIntent,
        change: DurableChange,
    ) -> Task<Message> {
        let scope = self.show_channel(id, change);
        if self.durable.active_channel != Some(id) {
            return scope;
        }
        let default = if created {
            self.ensure_new_channel_default_pane(intent)
        } else {
            self.ensure_default_pane()
        };
        Task::batch([scope, default])
    }

    /// The project a command that names none acts on: that of the channel or
    /// worktree in front, or the one the sidebar points at.
    pub(super) fn project_in_front(&self) -> Option<ProjectId> {
        self.durable
            .active_channel
            .and_then(|id| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
            })
            .map(|channel| channel.project_id)
            .or_else(|| {
                self.active_workspace
                    .as_deref()
                    .and_then(|path| self.worktree_at(path).map(|key| key.project_id))
            })
            .or_else(|| {
                sidebar::selected_project(&self.sidebar_model, &self.sidebar_state)
                    .map(|project| project.id)
            })
            .or_else(|| {
                self.sidebar_model
                    .projects
                    .first()
                    .map(|project| project.id)
            })
    }

    pub(super) fn new_project_channel(&mut self) -> Task<Message> {
        match self.project_in_front() {
            Some(project) => self.handle_channel_ui(Action::Create(project)),
            None => cosmic::task::message(Message::OpenRepository),
        }
    }

    pub(super) fn handle_channel_ui(&mut self, action: Action) -> Task<Message> {
        if let Action::SettleRetirements = action {
            self.retire_settled_empty_channels();
            return Task::none();
        }
        if let Action::ReopenTimedOut(id, sent) = action {
            if self
                .channel_ui
                .reopening
                .get(&id)
                .is_some_and(|pending| pending.sent == sent && !pending.retirement_answered)
            {
                self.fail_channel_reopen(id, "Could not confirm whether the channel closed. Reconnect the service and try reopening again.");
            }
            return Task::none();
        }
        if let Action::RetryDelete(id, deadline) = action {
            return self.poll_channel_deletion(id, deadline, Instant::now());
        }
        if let Action::SessionsClosed(id, operation, result) = action {
            if self
                .channel_ui
                .closing
                .get(&id)
                .is_none_or(|attempt| attempt.operation != operation)
            {
                return Task::none();
            }
            if result.is_ok() && self.workspace_write_held() && !self.channel_ui.was_deleted(id) {
                self.channel_ui
                    .deferred_writes
                    .insert(id, DeferredChannelWrite::CloseAccepted(operation));
                return Task::none();
            }
            let attempt = self.channel_ui.closing.remove(&id).unwrap();
            let requested_here = self
                .channel_ui
                .deleting
                .get(&id)
                .is_some_and(|deletion| deletion.requested_here);
            // The registry can remove the channel while its sessions close:
            // removing its project removes all the project's channels there,
            // and this window retires each as a peer's deletion. The deletion
            // is then done, not refused as changed; only a failed close of its
            // sessions is still worth saying.
            if self.channel_ui.was_deleted(id)
                && !self.durable.channels.iter().any(|channel| channel.id == id)
            {
                self.channel_ui.deleting.remove(&id);
                if let Err(error) = result {
                    self.status = Some(
                        TransientNotice::error(
                            Raised::asked_if(requested_here),
                            "The channel was removed, but closing its chats and terminals failed",
                        )
                        .with_workspace_error(error)
                        .with_key(NoticeKey::ChannelDelete(id)),
                    );
                }
                return Task::none();
            }
            let result = result
                .and_then(|()| {
                    self.channel_close_targets_current(id, &attempt).then_some(()).ok_or_else(|| {
                        "The channel's panes changed while its chats and terminals were closing; review them before deleting again".into()
                    })
                })
                .and_then(|()| {
                    self.unsaved_channel_editors(&attempt.members)
                        .is_empty()
                        .then_some(())
                        .ok_or_else(|| {
                            "An editor in the channel has unsaved changes; save or discard them before deleting again".into()
                        })
                });
            return match result {
                Ok(()) => {
                    // Managed teardown can remove these captured-open panes
                    // from the channel before its validated receipt arrives.
                    // Remember their deleted origin while the exact capture
                    // still names them; they are not ordinary undo history.
                    self.channel_ui
                        .deleted_cards
                        .extend(attempt.panes.iter().map(|pane| pane.card));
                    self.delete_closed_channels(vec![id])
                }
                Err(error) => {
                    self.fail_channel_deletion(id, error);
                    Task::none()
                }
            };
        }
        if self.window_exit.update_prepared
            || (self.modal_is_open() && !action.answers_own_dialog())
        {
            return Task::none();
        }
        // Declining a deletion waits for nothing.
        if self.focused_repository_is_saving() && !matches!(action, Action::Dismiss) {
            self.report_command_awaits_save();
            return Task::none();
        }
        match action {
            Action::SessionsClosed(..)
            | Action::RetryDelete(..)
            | Action::ReopenTimedOut(..)
            | Action::SettleRetirements => {
                unreachable!()
            }
            Action::RetryFailed(id) => {
                if !self.channel_ui.failed.contains_key(&id) {
                    return Task::none();
                }
                self.delete_channel(id)
            }
            Action::DismissFailed(id) => {
                if !self.channel_ui.was_deleted(id) && self.channel_ui.failed.remove(&id).is_some()
                {
                    self.resolve_notice(NoticeKey::ChannelDelete(id));
                    self.refresh_sidebar_channels();
                }
                Task::none()
            }
            Action::Create(project_id) => {
                let Some(id) =
                    self.create_channel(project_id, String::new(), Default::default(), None)
                else {
                    return Task::none();
                };
                let scope = self.show_channel_with_default(
                    id,
                    true,
                    TerminalStartIntent::Open,
                    DurableChange::Navigation,
                );
                self.persist();
                Task::batch([
                    scope,
                    sidebar::reveal(sidebar::selection_row_focus_id(
                        sidebar::SelectionRow::Channel(id),
                    ))
                    .map(cosmic::Action::App),
                ])
            }
            // A channel being deleted is not somewhere to go; its row offers
            // nothing, and this refuses anything that raced it.
            Action::Open(id) if self.channel_ui.is_deleting(id) => Task::none(),
            Action::Open(id) => {
                let shown = self.durable.active_channel == Some(id) && !self.slots_shown();
                // The row is the conversation's, so choosing it while a pane
                // that only stands beside that conversation is in front goes
                // to the conversation.
                if shown && let Some(chat) = self.chat_behind(id, self.remembered_focus()) {
                    return self.choose_workspace_card(chat);
                }
                if !shown {
                    self.set_aside_sign_in(id);
                }
                // Going to the channel already open goes back to the pane
                // last chosen there, not one the pointer crossed on its way
                // to the sidebar, and reveals it if it was scrolled out of
                // view so it can mount and take the keyboard. Callers going
                // to a pane of their own focus it themselves, so only this
                // plain open does this.
                let pane_visible = |workspace: &Workspace, card| {
                    if workspace.viewport_width() > 0.0 {
                        workspace.visibility(card) == Some(VisibilityClass::Visible)
                    } else {
                        workspace
                            .visibility(card)
                            .is_some_and(VisibilityClass::is_mounted)
                    }
                };
                let back = match self.remembered_focus() {
                    Some(card)
                        if shown
                            && (self.workspace.focused() != Some(card)
                                || (!self.workspace_inputs_blocked()
                                    && !pane_visible(&self.workspace, card))) =>
                    {
                        self.focus_workspace_card(card)
                    }
                    _ => Task::none(),
                };
                let scope = self.show_channel_with_default(
                    id,
                    false,
                    TerminalStartIntent::Background,
                    DurableChange::Navigation,
                );
                // With every tab there closed, the channel would open empty.
                let away = self
                    .put_away_in_emptied(id)
                    .map_or_else(Task::none, |card| self.focus_attention_card(card));
                Task::batch([back, scope, away])
            }
            Action::Delete(id) => self.begin_channel_deletion(id, false),
            Action::RequestDelete(id) => self.begin_channel_deletion(id, true),
            Action::ConfirmDelete => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                let Some(deletion) = self.channel_ui.dialog.take() else {
                    return Task::none();
                };
                self.delete_consented_channel(deletion.channel, &deletion.consent)
            }
            Action::Dismiss => {
                // Declining to delete a channel whose deletion failed is the
                // answer to that failure, so its row stops asking.
                if let Some(dismissed) = self.channel_ui.dialog.take()
                    && !self.channel_ui.was_deleted(dismissed.channel)
                    && self.channel_ui.failed.remove(&dismissed.channel).is_some()
                {
                    self.refresh_sidebar_channels();
                }
                self.focus_after_dialog()
            }
        }
    }

    /// Adds a channel to `project_id` and publishes it, without entering it.
    ///
    /// An empty `title` means the channel awaits its first accepted prompt; a
    /// nonempty one, including a user's, is never replaced by that prompt.
    /// `checkout` names the linked worktree the channel works in, and `None`
    /// keeps it in the project's main checkout.
    pub(super) fn create_channel(
        &mut self,
        project_id: ProjectId,
        title: String,
        title_source: crate::model::ChannelTitleSource,
        checkout: Option<PathBuf>,
    ) -> Option<ChannelId> {
        if self.refuse_workspace_write() {
            return None;
        }
        self.protect_channel_creation(project_id, checkout.as_deref())?;
        let id = ChannelId::new();
        // The registry assigns the real rank and this window learns it from
        // the answer to the publish below. Until then it takes one more than
        // the highest rank it knows, which is what the registry would assign
        // and what keeps two channels created before any answer arrives in the
        // order they were made.
        let ordinal = self.next_provisional_ordinal();
        Arc::make_mut(&mut self.durable)
            .channels
            .push(ProjectChannel {
                title_source,
                id,
                project_id,
                title,
                ordinal,
                // Not shared until the registry answers the publish below.
                // Claiming it early would let a registry that never received
                // the create retire it on a reconnect.
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout,
            });
        self.publish_channel_creation(id, project_id);
        self.sidebar_state.reveal_project(project_id);
        Some(id)
    }

    pub(super) fn protect_channel_creation(
        &mut self,
        project_id: ProjectId,
        checkout: Option<&Path>,
    ) -> Option<()> {
        let project = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.id == project_id)?;
        if self.project_ui.removing.contains_key(&project.repository)
            || self.project_ui.closed.contains(&project.repository)
        {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "That project is being removed.",
            ));
            return None;
        }
        // Its new panes start in this directory, so it must not be removed
        // while the channel is being made.
        let directory = match checkout {
            Some(checkout) if super::worktree_ui::worktree_directory_available(checkout) => {
                checkout.to_path_buf()
            }
            _ => super::worktree_ui::project_main_checkout(project),
        };
        if let Err(error) = self.worktree_protections.protect_next(&directory) {
            self.status = Some(super::worktree_ui::worktree_hold_notice(error));
            return None;
        }
        Some(())
    }

    /// Where `card` was when it closed, when this window can tell: the scope
    /// it was closed from, or else the one shared view that records removing
    /// it. A deleted origin or more than one such view identifies no surviving
    /// channel, so the card returns to its worktree. Only an unknown origin
    /// leaves placement to the channel where the picker was opened.
    pub(super) fn closed_card_home(&self, card: CardId) -> Option<ClosedCardHome> {
        if self.channel_ui.deleted_cards.contains(&card) {
            return Some(ClosedCardHome::Strip);
        }
        let closed_from = self
            .recently_closed
            .iter()
            .rev()
            .find(|(state, _)| state.id == card)
            .and_then(|(_, destination)| destination.as_ref());
        let channel = match closed_from {
            Some(WorkspaceDestination::Channel(id)) => *id,
            Some(
                WorkspaceDestination::Worktree(_)
                | WorkspaceDestination::Folder(_)
                | WorkspaceDestination::Bot(_),
            ) => {
                return Some(ClosedCardHome::Strip);
            }
            None => {
                let mut views = self
                    .workspace_model
                    .views
                    .iter()
                    .filter(|view| view.retired.contains(&card));
                let view = views.next()?;
                if views.next().is_some() {
                    return Some(ClosedCardHome::Strip);
                }
                match view.scope {
                    crate::workspace_model::views::Scope::Channel(id) => id,
                    crate::workspace_model::views::Scope::Worktree { .. } => {
                        return Some(ClosedCardHome::Strip);
                    }
                }
            }
        };
        self.closed_channel_home(channel)
    }

    /// The channel a card closed in `id` returns to: `id` itself, or the
    /// channel that revived it, while it is still there to enter, or else a
    /// retired one this window can recreate.
    pub(super) fn closed_channel_home(&self, mut id: ChannelId) -> Option<ClosedCardHome> {
        // Each revival maps a retired identity to a newer one, so the chain
        // is acyclic and no longer than the map.
        for _ in 0..self.channel_ui.revived.len() {
            match self.channel_ui.revived.get(&id) {
                Some(&next) => id = next,
                None => break,
            }
        }
        let present = self.durable.channels.iter().any(|channel| channel.id == id)
            && !self.channel_ui.is_deleting(id);
        if present {
            return Some(if self.channel_retiring(id) {
                ClosedCardHome::Pending(id)
            } else {
                ClosedCardHome::Channel(id)
            });
        }
        // A channel gone any other way, deleted by the user in any window,
        // is gone for good, and its cards reopen in their worktree.
        Some(
            if self
                .channel_ui
                .emptied
                .iter()
                .any(|emptied| emptied.id == id)
            {
                ClosedCardHome::Retired(id)
            } else {
                ClosedCardHome::Strip
            },
        )
    }

    /// Whether a chat kept from channel `id` reopens from `scope`: from the
    /// channel it now resolves to, or, once that channel retired, from the
    /// project's worktrees, where the window fell back to when it retired.
    /// Another channel keeps reopening its own panes.
    pub(super) fn closed_channel_reopens_from(
        &self,
        id: ChannelId,
        scope: Option<WorkspaceDestination>,
    ) -> bool {
        match self.closed_channel_home(id) {
            Some(ClosedCardHome::Channel(home) | ClosedCardHome::Pending(home)) => {
                scope == Some(WorkspaceDestination::Channel(home))
            }
            Some(ClosedCardHome::Retired(retired)) => {
                let project = self
                    .channel_ui
                    .emptied
                    .iter()
                    .find(|emptied| emptied.id == retired)
                    .map(|emptied| emptied.project_id);
                !matches!(scope, Some(WorkspaceDestination::Channel(_)))
                    && project.is_some()
                    && project == self.destination_project(scope)
            }
            Some(ClosedCardHome::Strip) | None => false,
        }
    }

    /// A timed out answer does not cancel the edit already in the publisher.
    /// Keep its identity fenced until the registry answers definitively.
    fn channel_retiring(&self, id: ChannelId) -> bool {
        self.channel_ui.retiring.contains_key(&id)
    }

    pub(super) fn defer_channel_reopen(
        &mut self,
        home: ClosedCardHome,
        intent: Reopen,
    ) -> Option<Task<Message>> {
        let ClosedCardHome::Pending(id) = home else {
            return None;
        };
        let creation_ordinal = self
            .workspace_model
            .channel(id)
            .map(|channel| channel.ordinal)
            .or_else(|| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                    .map(|channel| channel.ordinal)
            })?;
        let home = crate::workspace_model::ChannelIncarnation {
            registry: self.workspace_model.identity,
            channel: id,
            creation_ordinal,
        };
        let pending = self
            .channel_ui
            .reopening
            .entry(id)
            .or_insert_with(|| PendingReopen {
                home,
                sent: std::time::Instant::now(),
                intents: Vec::new(),
                retirement_answered: false,
            });
        if let Some(index) = pending
            .intents
            .iter()
            .position(|current| current.card() == intent.card())
        {
            // A cancelled picker can select the same conversation in a new
            // generation. Keep the latest intent, including its cancel fence.
            pending.intents[index] = intent;
            return Some(Task::none());
        }
        pending.intents.push(intent);
        let sent = pending.sent;
        Some(cosmic::task::future(async move {
            tokio::time::sleep(RETIREMENT_ANSWERED).await;
            Message::ChannelUi(Action::ReopenTimedOut(id, sent))
        }))
    }

    pub(super) fn finish_channel_reopen(&mut self, id: ChannelId) -> Task<Message> {
        if self.workspace_write_held() {
            if let Some(pending) = self.channel_ui.reopening.get_mut(&id) {
                pending.retirement_answered = true;
            }
            return Task::none();
        }
        let Some(pending) = self.channel_ui.reopening.remove(&id) else {
            return Task::none();
        };
        let same_home = pending.home.registry == self.workspace_model.identity
            && self
                .workspace_model
                .channel(id)
                .is_none_or(|channel| channel.ordinal == pending.home.creation_ordinal);
        let mut tasks = Vec::new();
        for intent in pending.intents {
            match intent {
                Reopen::Conversation {
                    entry,
                    generation,
                    replace,
                    read_history,
                } => {
                    tasks.push(self.finish_deferred_conversation(
                        *entry,
                        generation,
                        replace,
                        same_home,
                        read_history,
                    ));
                }
                Reopen::Pane(card) if same_home => tasks.push(self.reopen_closed_pane(card)),
                Reopen::Pane(_) => {}
            }
        }
        Task::batch(tasks)
    }

    /// The writable observer installed the same registry's current model.
    /// Recheck each completion rather than authorizing it from the held view.
    pub(super) fn resume_workspace_channel_writes(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for (id, write) in std::mem::take(&mut self.channel_ui.deferred_writes) {
            let changed = "The channel changed while your projects were loading. Review it before deleting again.";
            match write {
                DeferredChannelWrite::CloseAccepted(operation) => tasks
                    .push(self.handle_channel_ui(Action::SessionsClosed(id, operation, Ok(())))),
                DeferredChannelWrite::WaitingToClose { target, deadline } => {
                    if !self
                        .channel_ui
                        .deleting
                        .get(&id)
                        .is_some_and(|deletion| deletion.deadline == deadline)
                    {
                        continue;
                    }
                    if self.deferred_channel_deletion_current(id, &target) {
                        // Waiting for the workspace does not spend a session's
                        // separate deadline to finish opening.
                        let now = Instant::now();
                        let deadline = now + CHANNEL_DELETE_START_TIMEOUT;
                        self.channel_ui.deleting.get_mut(&id).unwrap().deadline = deadline;
                        tasks.push(self.poll_channel_deletion(id, deadline, now));
                    } else {
                        self.give_up_channel_deletion(id);
                        self.channel_ui.failed.insert(id, changed.into());
                        self.status = Some(TransientNotice::warning(Raised::Asked, changed));
                        self.refresh_sidebar_channels();
                    }
                }
                DeferredChannelWrite::EditorsResolved(target) => {
                    if self.deferred_channel_deletion_current(id, &target) {
                        tasks.push(self.resume_channel_deletion(id));
                    } else {
                        self.cancel_channel_deletion(id);
                        self.status = Some(TransientNotice::warning(Raised::Asked, changed));
                    }
                }
            }
        }
        let acknowledged: Vec<_> = self
            .channel_ui
            .reopening
            .iter()
            .filter(|(_, pending)| pending.retirement_answered)
            .map(|(&id, pending)| (id, pending.home))
            .collect();
        for (id, home) in acknowledged {
            if home.registry == self.workspace_model.identity
                && self
                    .workspace_model
                    .channel(id)
                    .is_none_or(|channel| channel.ordinal == home.creation_ordinal)
            {
                tasks.push(self.finish_channel_reopen(id));
            } else {
                self.fail_channel_reopen(
                    id,
                    "Your projects changed meanwhile. Reopen this pane again if it is still available.",
                );
            }
        }
        for (card, deferred) in std::mem::take(&mut self.channel_ui.deferred_titles) {
            if deferred.home.registry == self.workspace_model.identity
                && self
                    .workspace_model
                    .channel(deferred.home.channel)
                    .is_some_and(|channel| channel.ordinal == deferred.home.creation_ordinal)
                && self
                    .card_state(card)
                    .is_some_and(|card| card.existence.is_open() && card.kind == deferred.source)
                && self.durable.channels.iter().any(|channel| {
                    channel.id == deferred.home.channel
                        && self.channel_primary_chat(channel) == Some(card)
                })
            {
                self.suggest_channel_title(card, deferred.title, deferred.title_source);
            }
        }
        Task::batch(tasks)
    }

    pub(super) fn fail_channel_reopen(&mut self, id: ChannelId, error: &str) {
        let Some(pending) = self.channel_ui.reopening.remove(&id) else {
            return;
        };
        let mut active = false;
        for intent in pending.intents {
            match intent {
                Reopen::Conversation { generation, .. } => {
                    active |= self.fail_deferred_conversation(generation, error);
                }
                Reopen::Pane(_) => active = true,
            }
        }
        if active {
            self.status = Some(TransientNotice::warning(Raised::Asked, error));
        }
    }

    pub(super) fn forget_channel_revival(&mut self, id: ChannelId) {
        self.channel_ui.emptied.retain(|emptied| emptied.id != id);
        self.channel_ui.revived.remove(&id);
        self.channel_ui.retiring.remove(&id);
    }

    /// Enters the channel a closed card returns to, recreating it if it
    /// retired, and keeps it from retiring under the card about to arrive.
    /// `None` when the card belongs to no channel this window can enter.
    pub(super) fn enter_closed_card_home(&mut self, home: ClosedCardHome) -> Option<Task<Message>> {
        let (id, reveal) = match home {
            ClosedCardHome::Channel(id) => {
                self.channel_ui
                    .retire_candidates
                    .retain(|candidate, _| candidate.channel != id);
                // No longer empty, so no longer a channel to revive, but one
                // whose automatic name left with its conversation.
                if let Some(index) = self
                    .channel_ui
                    .emptied
                    .iter()
                    .position(|emptied| emptied.id == id)
                {
                    let emptied = self.channel_ui.emptied.remove(index);
                    self.remember_channel_name(id, emptied.title, emptied.title_source);
                }
                (id, Task::none())
            }
            ClosedCardHome::Retired(id) => {
                let id = self.revive_channel(id)?;
                (
                    id,
                    sidebar::reveal(sidebar::selection_row_focus_id(
                        sidebar::SelectionRow::Channel(id),
                    ))
                    .map(cosmic::Action::App),
                )
            }
            ClosedCardHome::Pending(_) | ClosedCardHome::Strip => return None,
        };
        let scope = self.select_channel(id);
        (self.durable.active_channel == Some(id)).then(|| Task::batch([scope, reveal]))
    }

    /// The project `scope` belongs to.
    fn destination_project(&self, scope: Option<WorkspaceDestination>) -> Option<ProjectId> {
        match scope? {
            WorkspaceDestination::Channel(id) => self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .map(|channel| channel.project_id),
            WorkspaceDestination::Folder(project) => Some(project),
            WorkspaceDestination::Bot(_) => None,
            WorkspaceDestination::Worktree(worktree) => self
                .sidebar_model
                .projects
                .iter()
                .find(|project| project.worktrees.iter().any(|row| row.id == worktree))
                .map(|project| project.id),
        }
    }

    /// Takes back a revival that received no card, so the channel is not left
    /// empty where nothing would retire it, and stays revivable.
    pub(super) fn abandon_empty_revival(
        &mut self,
        retired: ChannelId,
        previous: (Option<ChannelId>, Option<PathBuf>),
    ) -> Task<Message> {
        let Some(&revived) = self.channel_ui.revived.get(&retired) else {
            return Task::none();
        };
        if self.channel_has_open_card(revived) {
            return Task::none();
        }
        let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == revived)
        else {
            return Task::none();
        };
        let snapshot = EmptiedChannel {
            id: retired,
            project_id: channel.project_id,
            title: channel.title.clone(),
            title_source: channel.title_source,
            checkout: channel.checkout.clone(),
        };
        self.channel_ui.revived.remove(&retired);
        self.remember_emptied(snapshot);
        let retired = self.retire_channel(revived, Removal::Here);
        // Back where reopening started, not wherever retiring would land.
        let returned = match previous {
            (Some(channel), _) if self.durable.channels.iter().any(|row| row.id == channel) => {
                self.select_channel(channel)
            }
            (_, Some(path)) => self.select_worktree(path, false),
            _ => Task::none(),
        };
        Task::batch([retired, returned])
    }

    /// Keeps a snapshot of a channel this window emptied, newest last.
    fn remember_emptied(&mut self, snapshot: EmptiedChannel) {
        let state = &mut self.channel_ui;
        state.emptied.retain(|emptied| emptied.id != snapshot.id);
        state.emptied.push(snapshot);
        if state.emptied.len() > EMPTIED_CHANNELS {
            state.emptied.remove(0);
        }
    }

    /// Recreates a channel that retired when its last card closed, under its
    /// name and in its project. The old identity is gone for good, so the
    /// channel returns as a new one that the old identity now resolves to.
    fn revive_channel(&mut self, id: ChannelId) -> Option<ChannelId> {
        let index = self
            .channel_ui
            .emptied
            .iter()
            .position(|emptied| emptied.id == id)?;
        let emptied = self.channel_ui.emptied[index].clone();
        // A worktree removed since the channel emptied can no longer hold it,
        // so the channel comes back in the main checkout instead.
        let checkout = emptied.checkout.clone().filter(|checkout| {
            self.sidebar_model
                .project(emptied.project_id)
                .and_then(|project| {
                    super::worktree_ui::listed_worktree(
                        project,
                        &self.known_worktree_roots,
                        checkout,
                    )
                })
                .is_some()
        });
        let revived = self.create_channel(
            emptied.project_id,
            emptied.title.clone(),
            emptied.title_source,
            checkout,
        )?;
        self.channel_ui.emptied.remove(index);
        self.channel_ui.revived.insert(id, revived);
        self.remember_channel_name(revived, emptied.title, emptied.title_source);
        Some(revived)
    }

    /// A manual name survives its conversation leaving, so only an automatic
    /// one needs giving back.
    pub(super) fn remember_channel_name(
        &mut self,
        id: ChannelId,
        title: String,
        source: crate::model::ChannelTitleSource,
    ) {
        if !source.is_given() && !title.is_empty() {
            self.channel_ui.names.insert(id, (title, source));
        }
    }

    #[cfg(test)]
    pub(super) fn remember_channel_name_for_test(&mut self, id: ChannelId, title: String) {
        self.remember_channel_name(id, title, crate::model::ChannelTitleSource::Provider);
    }

    /// Gives a channel back the automatic name it had once the registry holds
    /// the pane that returned to it, which is when it forgets the name. Any
    /// name it holds by then, the conversation's own or one typed, wins.
    ///
    /// The name is the registry's own from before, not a new inference, so it
    /// needs no live conversation to vouch for it, which one that failed to
    /// reconnect could not.
    pub(super) fn restore_channel_names(&mut self) {
        if self.workspace_write_held() {
            return;
        }
        let names = std::mem::take(&mut self.channel_ui.names);
        for (id, (title, source)) in names {
            let Some(index) = self
                .durable
                .channels
                .iter()
                .position(|channel| channel.id == id)
            else {
                continue;
            };
            let arrived = self.workspace_model.views.iter().any(|view| {
                view.scope == crate::workspace_model::views::Scope::Channel(id)
                    && view
                        .panes
                        .iter()
                        .any(|pane| !view.retired.contains(&pane.id))
            });
            let Some(named) = self
                .workspace_model
                .channel(id)
                .map(|shared| !shared.title.is_empty())
                .filter(|_| arrived)
            else {
                self.channel_ui.names.insert(id, (title, source));
                continue;
            };
            if named {
                continue;
            }
            let channel = &mut Arc::make_mut(&mut self.durable).channels[index];
            channel.title = title.clone();
            channel.title_source = source;
            self.publish_model_edit(ModelEdit::SuggestChannelTitle { id, title, source });
            self.refresh_sidebar_channels();
            self.persist();
        }
    }

    /// Defer automatic retirement until the canonical view publication settles.
    /// A work-bearing channel survives its final conversation, across windows.
    pub(super) fn close_emptied_channels(&mut self, retired: &[CardId]) -> Task<Message> {
        let emptied = self.channels_emptied_by(retired);
        self.retire_closed_channels(&emptied)
    }

    /// Defer automatic retirement of channels emptied by retiring `retired`
    /// cards during the deletion of `project`'s worktree at `worktree`,
    /// together with any already-empty channel bound to that deleted worktree
    /// (such as one whose unused default chat was discarded when leaving it).
    pub(super) fn close_worktree_emptied_channels(
        &mut self,
        project: ProjectId,
        worktree: &Path,
        retired: &[CardId],
        same_device: bool,
    ) -> (Vec<ChannelId>, Task<Message>) {
        let mut emptied = self.channels_emptied_by(retired);
        if same_device
            && !self.project_ui.closing.contains_key(&project)
            && !self.project_ui.parked_channels.contains_key(&project)
        {
            for channel in &self.durable.channels {
                if channel.project_id != project
                    || emptied.contains(&channel.id)
                    || self.channel_ui.is_deleting(channel.id)
                    || self.channel_retiring(channel.id)
                    || self.channel_ui.reopening.contains_key(&channel.id)
                {
                    continue;
                }
                let Some(checkout) = channel.checkout.as_deref() else {
                    continue;
                };
                if !self.checkout_matches_worktree(checkout, worktree) {
                    continue;
                }
                let has_remaining_content = channel.cards.iter().any(|&card| {
                    !retired.contains(&card)
                        && self.is_channel_content(card)
                        && !self.chat_is_unused_default(card)
                        && !self.shared_views.defaults.contains_key(&card)
                        && self
                            .card_state(card)
                            .is_some_and(|state| state.existence.is_open())
                });
                let has_shared_content = self
                    .workspace_model
                    .views
                    .iter()
                    .find(|view| {
                        view.scope == crate::workspace_model::views::Scope::Channel(channel.id)
                    })
                    .is_some_and(|view| {
                        view.panes.iter().any(|pane| !retired.contains(&pane.id))
                            || self.channel_awaits_session(channel.id, view)
                    });
                if !has_remaining_content && !has_shared_content {
                    emptied.push(channel.id);
                }
            }
        }
        let task = self.retire_closed_channels(&emptied);
        (emptied, task)
    }

    fn checkout_matches_worktree(&self, checkout: &Path, worktree: &Path) -> bool {
        checkout == worktree
            || self.known_worktree_roots.is_alias(checkout, worktree)
            || self.known_worktree_roots.is_alias(worktree, checkout)
    }

    pub(super) fn channel_matches_worktree(
        &self,
        id: ChannelId,
        project: ProjectId,
        worktree: &Path,
    ) -> bool {
        self.durable.channels.iter().any(|channel| {
            channel.id == id
                && channel.project_id == project
                && channel
                    .checkout
                    .as_deref()
                    .is_some_and(|checkout| self.checkout_matches_worktree(checkout, worktree))
        })
    }

    fn retire_closed_channels(&mut self, emptied: &[ChannelId]) -> Task<Message> {
        // A bot's place stays, and shows its page.
        let emptied: Vec<_> = emptied
            .iter()
            .copied()
            .filter(|&channel| self.channel_bot(channel).is_none())
            .collect();
        if emptied.is_empty() {
            return Task::none();
        }
        self.capture_retire_candidates(&emptied, Retirement::Closed);
        // The closing card is still open here; settle after its close lands.
        // A published pane is still in its view until the registry answers
        // the removal, which keeps the channel waiting for that answer.
        cosmic::task::message(Message::ChannelUi(Action::SettleRetirements))
    }

    /// Retires channel `left`, which this window just navigated away from,
    /// when it holds nothing and is not named, as closing its last card would
    /// have. A channel can reach that state without one of its cards closing
    /// here: a pane moved out, a discarded composer, a peer's close, or a
    /// restore.
    pub(super) fn retire_left_channel(&mut self, left: Option<ChannelId>) {
        let Some(left) = left.filter(|&id| self.durable.active_channel != Some(id)) else {
            return;
        };
        if self.channel_retires_unattended(left) {
            self.capture_retire_candidates(&[left], Retirement::Unattended);
            self.retire_settled_empty_channels();
        }
    }

    /// A failed move can leave a channel whose empty view is still being
    /// seeded. Capture its incarnation now and retire it once the view settles.
    pub(super) fn retire_failed_move_channel(
        &mut self,
        home: crate::workspace_model::ChannelIncarnation,
    ) {
        let channel = home.channel;
        if self.workspace_model.identity == home.registry
            && self
                .workspace_model
                .channel(channel)
                .is_some_and(|row| row.ordinal == home.creation_ordinal)
            && self.durable.active_channel != Some(channel)
            && !self.channel_is_named(channel)
            && !self.channel_ui.is_deleting(channel)
            && !self.channel_retiring(channel)
            && !self.channel_ui.reopening.contains_key(&channel)
            && !self.channel_has_open_card(channel)
            && self
                .workspace_model
                .views
                .iter()
                .find(|view| view.scope == crate::workspace_model::views::Scope::Channel(channel))
                .is_none_or(|view| view.panes.is_empty())
        {
            self.capture_retire_candidates(&[channel], Retirement::Unattended);
            self.retire_settled_empty_channels();
        }
    }

    /// Asks once, after this window's restore settled and it joined the
    /// registry, to retire every unnamed channel it is not showing that holds
    /// nothing. Startup, including the relaunch an update makes, is when
    /// channels emptied while no window watched them are found.
    pub(super) fn sweep_empty_channels(&mut self) {
        if self.channel_ui.sweep != Sweep::Ready
            || self.shared_views.registry_unavailable
            || self.workspace_write_held()
            || self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
        {
            return;
        }
        self.channel_ui.sweep = Sweep::Done;
        let empty = self
            .durable
            .channels
            .iter()
            .map(|channel| channel.id)
            .filter(|&id| {
                self.durable.active_channel != Some(id) && self.channel_retires_unattended(id)
            })
            .collect::<Vec<_>>();
        if empty.is_empty() {
            return;
        }
        tracing::debug!(
            count = empty.len(),
            "retiring channels found empty at startup"
        );
        self.capture_retire_candidates(&empty, Retirement::Unattended);
        self.retire_settled_empty_channels();
    }

    /// The restore this window was launched to perform verified everything it
    /// saved, so the sweep may run once the registry is also joined. A failed
    /// restore never sweeps: what it left unattached must stay visible.
    pub(super) fn allow_empty_channel_sweep(&mut self) {
        if self.channel_ui.sweep == Sweep::Waiting {
            self.channel_ui.sweep = Sweep::Ready;
        }
        self.sweep_empty_channels();
    }

    /// Whether `id` may retire without the person closing anything in it:
    /// it holds nothing, and it is not named. A name is something they put
    /// there, so leaving a named channel keeps it, even one they have not
    /// used yet. An untitled channel has nothing of theirs to lose; the
    /// registry clears a title its conversation suggested when that
    /// conversation leaves.
    fn channel_retires_unattended(&self, id: ChannelId) -> bool {
        let parked = self.durable.channels.iter().any(|channel| {
            channel.id == id
                && (self.project_ui.closing.contains_key(&channel.project_id)
                    || self
                        .project_ui
                        .parked_channels
                        .contains_key(&channel.project_id))
        });
        // A bot's place stays, empty or not.
        !parked
            && !self.channel_is_named(id)
            && self.channel_holds_nothing(id)
            && self.channel_bot(id).is_none()
    }

    /// Whether `id` carries a name given to it rather than one suggested by
    /// its conversation: by a rename, or when it was made with a title.
    ///
    /// A rename made here counts before the registry answers it. Until then,
    /// a model the registry sent before the rename shows the old title.
    pub(super) fn channel_is_named(&self, id: ChannelId) -> bool {
        self.channel_ui
            .retitles
            .get(&id)
            .is_some_and(|retitles| retitles.gives_name)
            || self.durable.channels.iter().any(|channel| {
                channel.id == id && channel.title_source.is_given() && !channel.title.is_empty()
            })
    }

    /// Records that this window queued a change of channel `id`'s name for
    /// the registry: a rename, or with `gives_name` false a return to its
    /// automatic name. A rename keeps the channel named until the registry
    /// answers it (see [`Self::note_channel_retitle_answered`]).
    pub(super) fn note_channel_retitle_queued(&mut self, id: ChannelId, gives_name: bool) {
        let retitles = self.channel_ui.retitles.entry(id).or_default();
        retitles.unanswered += 1;
        retitles.gives_name = gives_name;
    }

    /// Records the registry's answer to the oldest change of channel `id`'s
    /// name this window still waits on: its receipt, or its refusal. The
    /// publisher sends them in order and each is answered once, so the
    /// latest is answered when none is left, and the registry's title then
    /// says whether the channel is named: a later clear leaves it unnamed.
    ///
    /// Only the latest one's own answer ends the wait. A model showing the
    /// name does not, nor does the answer to an earlier rename, even one to
    /// the same name (#4330): either may show a rename the window has since
    /// cleared, and the model after that clear shows the channel unnamed.
    /// Returns whether any is still waited on.
    pub(super) fn note_channel_retitle_answered(&mut self, id: ChannelId) -> bool {
        let std::collections::hash_map::Entry::Occupied(mut retitles) =
            self.channel_ui.retitles.entry(id)
        else {
            return false;
        };
        retitles.get_mut().unanswered -= 1;
        if retitles.get().unanswered == 0 {
            retitles.remove();
            return false;
        }
        true
    }

    /// Records that a change of channel `id`'s name could not be queued. The
    /// queue takes everything while its publisher lives, so no earlier
    /// change will be answered either, and the registry's title says whether
    /// the channel is named.
    pub(super) fn note_channel_retitle_unqueued(&mut self, id: ChannelId) {
        self.channel_ui.retitles.remove(&id);
    }

    /// Whether `id` holds nothing a person could lose with it, as this window
    /// and its copy of the registry see it: no open card of its own here, no
    /// pane in its shared view, and no session waiting to be shown in it.
    /// The registry repeats the view, work and session checks when it is
    /// asked to retire the channel.
    fn channel_holds_nothing(&self, id: ChannelId) -> bool {
        let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
        else {
            return false;
        };
        if self.workspace_model.channel(id).is_none()
            || self.channel_ui.is_deleting(id)
            || self.channel_retiring(id)
            || self.channel_ui.reopening.contains_key(&id)
        {
            return false;
        }
        let open_content = channel.cards.iter().any(|&card| {
            self.is_channel_content(card)
                && self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
        });
        if open_content {
            return false;
        }
        self.workspace_model
            .views
            .iter()
            .find(|view| view.scope == crate::workspace_model::views::Scope::Channel(id))
            .is_some_and(|view| view.panes.is_empty() && !self.channel_awaits_session(id, view))
    }

    /// Whether an open agent placed in `id` has not been shown in it yet, or
    /// failed to be: a detached session, which keeps the channel.
    fn channel_awaits_session(
        &self,
        id: ChannelId,
        view: &crate::workspace_model::views::View,
    ) -> bool {
        self.workspace_model
            .agents
            .iter()
            .any(|agent| agent.awaits_pane_in(id, &view.retired))
    }

    /// Records `ids` as retirement candidates under the incarnation the
    /// registry now holds, each with a snapshot that lets a card reopened from
    /// it bring it back. A close here outweighs finding the channel empty.
    fn capture_retire_candidates(&mut self, ids: &[ChannelId], retirement: Retirement) {
        for &id in ids {
            let Some(channel) = self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
            else {
                continue;
            };
            let snapshot = EmptiedChannel {
                id,
                project_id: channel.project_id,
                title: channel.title.clone(),
                title_source: channel.title_source,
                checkout: channel.checkout.clone(),
            };
            self.remember_emptied(snapshot);
        }
        let captured = ids.iter().filter_map(|&id| {
            let channel = self.workspace_model.channel(id)?;
            let home = crate::workspace_model::ChannelIncarnation {
                registry: self.workspace_model.identity,
                channel: id,
                creation_ordinal: channel.ordinal,
            };
            home.is_confirmed().then_some(home)
        });
        for home in captured.collect::<Vec<_>>() {
            let candidate = self
                .channel_ui
                .retire_candidates
                .entry(home)
                .or_insert(retirement);
            if retirement == Retirement::Closed {
                *candidate = retirement;
            }
        }
    }

    /// View publication supplies the settled revision. The registry checks
    /// that exact revision and the channel's incarnation before retiring it.
    pub(super) fn retire_settled_empty_channels(&mut self) {
        if self.workspace_write_held() {
            return;
        }
        let candidates = self
            .channel_ui
            .retire_candidates
            .iter()
            .map(|(&home, &retirement)| (home, retirement))
            .collect::<Vec<_>>();
        for (captured, retirement) in candidates {
            let channel = captured.channel;
            let Some(metadata) = self.workspace_model.channel(channel) else {
                self.channel_ui.retire_candidates.remove(&captured);
                continue;
            };
            if self.workspace_model.identity != captured.registry
                || metadata.ordinal != captured.creation_ordinal
            {
                self.channel_ui.retire_candidates.remove(&captured);
                continue;
            }
            let Some(view) =
                self.workspace_model.views.iter().find(|view| {
                    view.scope == crate::workspace_model::views::Scope::Channel(channel)
                })
            else {
                continue;
            };
            if !view.panes.is_empty() {
                continue;
            }
            // An empty view can precede a live pane's first publication. Closing
            // that pane later captures the channel again.
            // So can an agent's first adoption, which a failed restore can
            // leave undone; that session is not emptiness either.
            // A name given since it was found empty keeps it too.
            if self.channel_holds_unpublished_work(channel)
                || self.channel_awaits_session(channel, view)
                || (retirement != Retirement::Closed
                    && (self.channel_is_named(channel)
                        || self.durable.active_channel == Some(channel)))
            {
                self.channel_ui.retire_candidates.remove(&captured);
                continue;
            }
            let revision = view.revision;
            let edit = match retirement {
                Retirement::Closed => ModelEdit::RetireEmptyChannel {
                    home: captured,
                    expected_view_revision: revision,
                },
                Retirement::Unattended => ModelEdit::RetireUnnamedChannel {
                    home: captured,
                    expected_view_revision: revision,
                },
            };
            if self.publish_model_edit(edit) {
                self.channel_ui.retire_candidates.remove(&captured);
                self.channel_ui
                    .retiring
                    .insert(channel, (revision, std::time::Instant::now()));
            }
        }
    }

    /// The channels `retired` would leave without an open card.
    ///
    /// Channel membership is pruned of closed cards whenever the scope is
    /// persisted, so this must be read before the retirement is persisted;
    /// afterwards the channel no longer records that it held these cards.
    ///
    /// Only the channel's own content counts. A utility pane such as Settings
    /// belongs to the window and merely follows the user into whichever
    /// channel they are viewing, so closing it never empties a channel - the
    /// channel is shared with every window, whose conversations it would end
    /// - and it does not keep an otherwise empty channel alive either.
    pub(super) fn channels_emptied_by(&self, retired: &[CardId]) -> Vec<ChannelId> {
        self.durable
            .channels
            .iter()
            .filter(|channel| {
                channel
                    .cards
                    .iter()
                    .any(|&card| retired.contains(&card) && self.is_channel_content(card))
            })
            .filter(|channel| {
                !channel.cards.iter().any(|&card| {
                    !retired.contains(&card)
                        && self.is_channel_content(card)
                        && self
                            .card_state(card)
                            .is_some_and(|state| state.existence.is_open())
                })
            })
            .map(|channel| channel.id)
            .collect()
    }

    /// An automatic composer nobody used does not keep a channel alive; any
    /// other open content does, whether or not the registry has heard of it.
    pub(super) fn channel_holds_unpublished_work(&self, id: ChannelId) -> bool {
        self.durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .is_some_and(|channel| {
                channel.cards.iter().any(|&card| {
                    self.is_channel_content(card)
                        && !self.chat_is_unused_default(card)
                        && !self.shared_views.defaults.contains_key(&card)
                        && self
                            .card_state(card)
                            .is_some_and(|state| state.existence.is_open())
                })
            })
    }

    pub(super) fn channel_has_open_card(&self, id: ChannelId) -> bool {
        self.durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .is_some_and(|channel| {
                channel.cards.iter().any(|&card| {
                    self.card_state(card)
                        .is_some_and(|state| state.existence.is_open() && !state.kind.is_utility())
                })
            })
    }

    /// Whether `card` is part of what a channel holds, rather than a window
    /// utility pane that is only passing through it.
    fn is_channel_content(&self, card: CardId) -> bool {
        self.card_state(card)
            .is_none_or(|state| !state.kind.is_utility())
    }

    /// Opens a channel's delete confirmation. An empty channel goes at once
    /// unless `always_confirm`; any channel with conversations or unsaved
    /// editors always asks.
    fn begin_channel_deletion(&mut self, id: ChannelId, always_confirm: bool) -> Task<Message> {
        if self.channel_ui.is_deleting(id) || self.refuse_workspace_write() {
            return Task::none();
        }
        let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
        else {
            return Task::none();
        };
        let consent = self.channel_deletion_consent(channel);
        if consent.conversations == 0 && consent.unsaved.is_empty() && !always_confirm {
            return self.delete_channel(id);
        }
        self.open_channel_deletion_dialog(id, consent, false)
    }

    /// Where the delete confirmation takes the keyboard: Delete, or Cancel
    /// when the channel changed under an answer already given, so that the
    /// same key pressed again doesn't agree to what it now says.
    pub(super) fn channel_dialog_focus(&self) -> widget::Id {
        let ready = !self.workspace_write_held()
            && self
                .channel_ui
                .dialog
                .as_ref()
                .is_some_and(|dialog| !dialog.changed);
        QUESTION.initial_focus_if(ready, cancel_id(), confirm_id())
    }

    /// Shows the delete confirmation for `consent`.
    fn open_channel_deletion_dialog(
        &mut self,
        id: ChannelId,
        consent: Consent,
        changed: bool,
    ) -> Task<Message> {
        let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
        else {
            return Task::none();
        };
        let title = channel_display_title(channel, self.sidebar_model.project(channel.project_id))
            .into_owned();
        // Deleting a channel never touches Git; one working in a worktree
        // says so, since its name is the branch's.
        let kept = channel.checkout.as_ref().map(|_| {
            self.missing_checkout(id).map_or_else(
                || "Its worktree and branch stay as they are.".to_owned(),
                |missing| match &missing.branch {
                    Some(branch) => format!("The branch {branch} stays in the repository."),
                    None => "Its branch stays in the repository.".to_owned(),
                },
            )
        });
        self.channel_ui.dialog = Some(Deletion {
            channel: id,
            title,
            consent,
            changed,
            failure: self.channel_ui.failed.get(&id).cloned(),
            kept,
        });
        iced::widget::operation::focus(self.channel_dialog_focus()).map(cosmic::Action::App)
    }

    /// Whether this editor holds work that closing it would lose: unsaved
    /// changes, a save still in flight, or a save whose outcome is unresolved.
    pub(super) fn editor_holds_unsaved_work(&self, card: CardId) -> bool {
        self.cards
            .get(&card)
            .is_some_and(CardRuntime::blocks_navigation)
    }

    /// The editors among `cards` that deleting them would lose work in. Every
    /// way of deleting a channel asks this before it closes anything.
    pub(super) fn unsaved_channel_editors(&self, cards: &[CardId]) -> Vec<CardId> {
        cards
            .iter()
            .copied()
            .filter(|card| self.editor_holds_unsaved_work(*card))
            .collect()
    }

    /// What deleting `channel` now would close and lose, for a confirmation
    /// to show and later hold the deletion to.
    pub(super) fn channel_deletion_consent(&self, channel: &ProjectChannel) -> Consent {
        let mut panes: Vec<_> = channel
            .cards
            .iter()
            .filter_map(|card| self.card_state(*card))
            .filter(|state| state.existence.is_open() && !state.kind.is_utility())
            .map(|state| (state.id, PaneSource::of(&state.kind)))
            .collect();
        panes.sort_by_key(|(card, _)| *card);
        let unsaved = self
            .unsaved_channel_editors(&channel.cards)
            .into_iter()
            .map(|card| (card, self.unsaved_editor_name(card)))
            .collect();
        Consent {
            panes,
            conversations: self.channel_conversation_count(channel),
            unsaved,
        }
    }

    /// The file an unsaved editor has open, as its pane would name it.
    pub(super) fn unsaved_editor_name(&self, card: CardId) -> String {
        match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime
                .selected_path()
                .map(|path| path.display().to_string()),
            _ => None,
        }
        .or_else(|| {
            self.card_state(card)
                .map(|state| self.card_display_title(state).to_owned())
        })
        .unwrap_or_else(|| "An editor".into())
    }

    /// Goes ahead with a deletion the user confirmed, provided the channel
    /// still holds only what they were shown. Otherwise the confirmation
    /// comes back with what it holds now, and nothing is closed.
    fn delete_consented_channel(&mut self, id: ChannelId, consent: &Consent) -> Task<Message> {
        let Some(current) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .map(|channel| self.channel_deletion_consent(channel))
        else {
            return Task::none();
        };
        if !consent.covers(&current) {
            return self.open_channel_deletion_dialog(id, current, true);
        }
        if current.unsaved.is_empty() {
            return self.delete_channel(id);
        }
        // Each unsaved editor is offered Save first, as closing it alone
        // would; the deletion continues once every one is resolved.
        let editors = current.unsaved.iter().map(|(card, _)| *card).collect();
        self.channel_ui.resolving = Some((id, consent.clone()));
        self.begin_dirty_close(DirtyCloseIntent::Channel(id), editors)
    }

    /// The unsaved editors of a confirmed deletion are saved or discarded.
    pub(super) fn resume_channel_deletion(&mut self, id: ChannelId) -> Task<Message> {
        if self.workspace_write_held() {
            if self
                .channel_ui
                .resolving
                .as_ref()
                .is_some_and(|(resolving, _)| *resolving == id)
                && let Some(target) = self.deferred_channel_deletion(id)
            {
                self.channel_ui
                    .deferred_writes
                    .insert(id, DeferredChannelWrite::EditorsResolved(target));
            }
            return Task::none();
        }
        match self.channel_ui.resolving.take() {
            Some((resolving, consent)) if resolving == id => {
                self.delete_consented_channel(id, &consent)
            }
            other => {
                self.channel_ui.resolving = other;
                Task::none()
            }
        }
    }

    fn deferred_channel_deletion(&self, id: ChannelId) -> Option<DeferredChannelDeletion> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        Some(DeferredChannelDeletion {
            registry: self.workspace_model.identity,
            ordinal: self
                .workspace_model
                .channel(id)
                .map(|channel| channel.ordinal),
            project: channel.project_id,
            consent: self.channel_deletion_consent(channel),
        })
    }

    fn deferred_channel_deletion_current(
        &self,
        id: ChannelId,
        target: &DeferredChannelDeletion,
    ) -> bool {
        self.workspace_model.identity == target.registry
            && self
                .workspace_model
                .channel(id)
                .map(|channel| channel.ordinal)
                == target.ordinal
            && self.durable.channels.iter().any(|channel| {
                channel.id == id
                    && channel.project_id == target.project
                    && target
                        .consent
                        .covers(&self.channel_deletion_consent(channel))
            })
    }

    pub(super) fn cancel_channel_deletion(&mut self, id: ChannelId) {
        if self
            .channel_ui
            .resolving
            .as_ref()
            .is_some_and(|(resolving, _)| *resolving == id)
        {
            self.channel_ui.resolving = None;
        }
    }

    /// Whether channel `id`, just asked to be deleted, is going or gone rather
    /// than refused.
    pub(super) fn channel_deletion_started(&self, id: ChannelId) -> bool {
        self.channel_ui.is_deleting(id)
            || !self.durable.channels.iter().any(|channel| channel.id == id)
    }

    /// Why `cards` cannot be deleted with their channel yet, if anything.
    pub(super) fn channel_deletion_blocker(&self, cards: &[CardId]) -> Option<&'static str> {
        self.channel_move_blocker(cards).or_else(|| {
            cards
                .iter()
                .any(|&card| self.editor_holds_unsaved_work(card))
                .then_some("Save or discard the unsaved editor changes in this channel before deleting it.")
        })
    }

    /// Why `cards` cannot be deleted with their channel yet, apart from
    /// unsaved editors, which a confirmation offers to save.
    pub(super) fn channel_move_blocker(&self, cards: &[CardId]) -> Option<&'static str> {
        cards
            .iter()
            .any(|card| self.pane_transfer_pending(*card))
            .then_some("Wait for the pane move to finish before deleting this channel.")
    }

    /// The open conversations - chats and terminals - that deleting
    /// `channel` closes with it.
    pub(super) fn channel_conversation_count(&self, channel: &ProjectChannel) -> usize {
        channel
            .cards
            .iter()
            .filter(|card| {
                self.durable.cards.iter().any(|state| {
                    state.id == **card
                        && state.existence.is_open()
                        && matches!(&state.kind, CardKind::Chat(_) | CardKind::Terminal(_))
                })
            })
            .count()
    }

    /// The saved sessions deleting a channel of `cards` asks the daemon to
    /// close. A fenced pane's saved session is unconfirmed, so nothing is
    /// asked of its agent: deleting the channel retires only the pane.
    pub(super) fn channel_sessions_to_close(&self, cards: &[CardId]) -> Vec<CardKind> {
        self.channel_cards_to_close(cards)
            .map(|card| card.kind.clone())
            .collect()
    }

    /// Whether deleting a channel of `cards` leaves the daemon a conversation
    /// to close: whether [`Self::channel_sessions_to_close`] holds a chat or
    /// a terminal, asked without cloning every card's kind.
    fn channel_holds_sessions(&self, cards: &[CardId]) -> bool {
        self.channel_cards_to_close(cards)
            .any(|card| matches!(card.kind, CardKind::Terminal(_) | CardKind::Chat(_)))
    }

    /// The open, unfenced cards of `cards`: those whose saved sessions
    /// deleting their channel asks the daemon to close.
    fn channel_cards_to_close<'a>(
        &'a self,
        cards: &'a [CardId],
    ) -> impl Iterator<Item = &'a CardState> + 'a {
        self.durable.cards.iter().filter(move |card| {
            cards.contains(&card.id)
                && card.existence.is_open()
                && !self.shared_views.quarantined.contains(&card.id)
        })
    }

    /// Removes a channel along with everything that existed only inside it.
    ///
    /// A channel's conversations are reachable nowhere else, so they are
    /// retired with it rather than left behind as durable cards no scope can
    /// show - the same treatment worktree deletion gives the cards of the
    /// directory it removes.
    pub(super) fn delete_channel(&mut self, id: ChannelId) -> Task<Message> {
        if !self.channel_ui.was_deleted(id) && self.refuse_workspace_write() {
            return Task::none();
        }
        // Its sessions and checkout are another device's; every route to a
        // deletion, a selection's included, meets this.
        if self.refuse_channel_elsewhere(id) {
            return Task::none();
        }
        self.delete_channels(vec![id], true)
    }

    /// Deletes each of `ids` as [`Self::delete_channel`] deletes one, in one
    /// pass over the window: a project's close takes all its channels at once.
    ///
    /// Each channel is refused, held for a session still starting, or closed
    /// on its own, so a refusal leaves only that channel to retry. What every
    /// channel would otherwise repeat is done once for the lot: the sidebar
    /// shows them all deleting, the workspace leaves the active one for a
    /// channel that stays, and the channels with no session to close that the
    /// registry doesn't list retire together, with one projection and one save.
    fn delete_channels(&mut self, ids: Vec<ChannelId>, requested_here: bool) -> Task<Message> {
        let mut started = Vec::with_capacity(ids.len());
        for id in ids {
            if self.channel_ui.is_deleting(id) {
                self.channel_ui.deferred_project_deletions.remove(&id);
                continue;
            }
            let Some((cards, project)) = self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .map(|channel| (channel.cards.clone(), channel.project_id))
            else {
                self.channel_ui.deferred_project_deletions.remove(&id);
                continue;
            };
            if let Some(blocker) = self.channel_deletion_blocker(&cards) {
                self.status = Some(TransientNotice::warning(Raised::Asked, blocker));
                continue;
            }
            self.channel_ui.deferred_project_deletions.remove(&id);
            let deadline = Instant::now() + CHANNEL_DELETE_START_TIMEOUT;
            self.channel_ui.deleting.insert(
                id,
                PendingDeletion {
                    deadline,
                    requested_here: requested_here || self.project_cleanup_requested_here(project),
                    asked: false,
                    given_up: 0,
                    kept_here: Vec::new(),
                    accepted: None,
                },
            );
            // A channel the user deleted stays deleted; reopening one of its
            // cards does not bring it back.
            self.fail_channel_reopen(
                id,
                "Reopening was cancelled because the channel is being deleted.",
            );
            self.forget_channel_revival(id);
            self.channel_ui.failed.remove(&id);
            // This attempt answers for itself; the last one's report is stale.
            self.resolve_notice(NoticeKey::ChannelDelete(id));
            if self.refuse_unclosable_channel(id, &cards) {
                continue;
            }
            started.push((id, cards, deadline));
        }
        if started.is_empty() {
            return Task::none();
        }
        // Settling spawns and closing sessions take a round trip each, and the
        // rows report them meanwhile. The workspace leaves the channel now, so
        // nothing the user does in the meantime lands in a channel whose
        // sessions are being closed. Every channel going is already marked
        // deleting, so it lands on one that stays rather than passing through
        // each of the others on the way. Its neighbours are read while the
        // sidebar still draws its row.
        let successor = self
            .durable
            .active_channel
            .filter(|active| started.iter().any(|(id, ..)| id == active))
            .and_then(|active| {
                self.durable
                    .channels
                    .iter()
                    .position(|channel| channel.id == active)
            })
            .map(|index| self.channel_successor(index));
        // The keyboard asked for this on the channel's own row, which is on
        // its way out, so it goes on to the row beside it. Leaving the channel
        // that is shown takes it to the one shown instead.
        let next_row = if requested_here && successor.is_none() {
            let leaving = started
                .iter()
                .map(|(id, ..)| sidebar::SelectionRow::Channel(*id))
                .collect::<Vec<_>>();
            let beside = self.sidebar_row_beside(&leaving);
            Self::hand_on_from_sidebar_rows(leaving, beside)
        } else {
            Task::none()
        };
        self.refresh_sidebar_channels();
        let leave = match successor {
            Some((project_id, successor)) if requested_here => {
                self.land_after_channel(project_id, successor)
            }
            Some((project_id, successor)) => {
                self.unasked(|app| app.land_after_channel(project_id, successor))
            }
            None => Task::none(),
        };
        let mut tasks = Vec::with_capacity(started.len() + 2);
        tasks.push(leave);
        let mut closed = Vec::new();
        let mut closing = Vec::new();
        for (id, cards, deadline) in started {
            self.cancel_pending_channel_chat_starts(&cards);
            if self.channel_has_starting_session(&cards) {
                tasks.push(wait_for_channel_start(id, deadline));
            } else if self.channel_holds_sessions(&cards) {
                closing.push(id);
            } else {
                closed.push(id);
            }
        }
        // The channels with nothing to close go first, so each close below
        // captures its channel as their save left it.
        tasks.push(self.delete_closed_channels(closed));
        for id in closing {
            tasks.push(self.close_deleted_channel_sessions(id));
        }
        tasks.push(next_row);
        Task::batch(tasks)
    }

    /// Abandons pending or stuck chat starts and unadmitted view holds for a
    /// channel the user explicitly asked to delete, so deletion proceeds
    /// immediately instead of timing out into a wall of failed-deletion rows.
    /// Any in-flight daemon start is recorded in `chat_ui.abandoned` by
    /// `chat_abandon_start` and torn down automatically if it later answers.
    /// What was written in the chats stays with them: the channel's retirement
    /// keeps it, and a deletion that fails leaves it in the pane.
    fn cancel_pending_channel_chat_starts(&mut self, cards: &[CardId]) {
        for &card in cards {
            let had_pending_admission = self.durable.pending_chat_admissions.contains_key(&card);
            if had_pending_admission {
                Arc::make_mut(&mut self.durable)
                    .pending_chat_admissions
                    .remove(&card);
            }
            let unattached_chat = matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime)) if runtime.handle().is_none()
            );
            if had_pending_admission
                || self.chat_start_in_flight(card)
                || self.chat_start_pending(card)
                || unattached_chat
            {
                let reopening = self.reopen_pending(card);
                self.chat_abandon_start(card);
                // A conversation still reopening had its draft kept for its
                // start to bring back. Now it goes back to the pane.
                if reopening && self.durable.kept_chat_drafts.contains_key(&card) {
                    self.reclaim_kept_draft_for_actor(card);
                }
            }
        }
    }

    fn channel_has_starting_session(&self, cards: &[CardId]) -> bool {
        cards
            .iter()
            .any(|card| self.pending_terminal_spawn(*card) || self.chat_start_in_flight(*card))
    }

    fn poll_channel_deletion(
        &mut self,
        id: ChannelId,
        deadline: Instant,
        now: Instant,
    ) -> Task<Message> {
        if self
            .channel_ui
            .deleting
            .get(&id)
            .is_none_or(|deletion| deletion.deadline != deadline || deletion.asked)
            || self.channel_ui.closing.contains_key(&id)
        {
            return Task::none();
        }
        if self.workspace_write_held()
            && !self.channel_ui.was_deleted(id)
            && let Some(target) = self.deferred_channel_deletion(id)
        {
            self.channel_ui.deferred_writes.insert(
                id,
                DeferredChannelWrite::WaitingToClose { target, deadline },
            );
            return Task::none();
        }
        let Some(cards) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .map(|channel| channel.cards.clone())
        else {
            self.channel_ui.deleting.remove(&id);
            self.refresh_sidebar_channels();
            return self.complete_closed_projects();
        };
        let blocker = self.channel_deletion_blocker(&cards);
        if blocker.is_none() {
            if self.refuse_unclosable_channel(id, &cards) {
                return Task::none();
            }
            self.cancel_pending_channel_chat_starts(&cards);
        }
        let starting = self.channel_has_starting_session(&cards);
        if let Some(reason) = blocker.or_else(|| {
            (starting && now >= deadline).then_some(
                "A chat or terminal in this channel did not finish starting. Check its pane, then retry deletion.",
            )
        }) {
            self.give_up_channel_deletion(id);
            self.channel_ui.failed.insert(id, reason.into());
            self.status =
                Some(TransientNotice::warning(Raised::Asked, reason).with_key(NoticeKey::ChannelDelete(id)));
            self.refresh_sidebar_channels();
            Task::none()
        } else if starting {
            wait_for_channel_start(id, deadline)
        } else if self.channel_holds_sessions(&cards) {
            self.close_deleted_channel_sessions(id)
        } else {
            self.delete_closed_channels(vec![id])
        }
    }

    /// What channel `id` holds as its sessions begin to close. A utility pane
    /// only visits the channel, and can leave it meanwhile.
    fn capture_channel_close(&self, id: ChannelId) -> Option<ChannelCloseAttempt> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let members = channel
            .cards
            .iter()
            .copied()
            .filter(|card| self.is_channel_content(*card))
            .collect::<Vec<_>>();
        let panes = self
            .channel_cards_to_close(&members)
            .map(|card| CapturedPane {
                card: card.id,
                kind: card.kind.clone(),
                shared: self
                    .workspace_model
                    .views
                    .iter()
                    .flat_map(|view| &view.panes)
                    .find(|pane| pane.id == card.id)
                    .map(|pane| pane.kind.clone()),
            })
            .collect();
        let inactive = members
            .iter()
            .copied()
            .filter(|card| {
                self.card_state(*card)
                    .is_none_or(|state| !state.existence.is_open())
            })
            .collect();
        Some(ChannelCloseAttempt {
            operation: uuid::Uuid::new_v4(),
            registry: self.workspace_model.identity,
            project: channel.project_id,
            members,
            inactive,
            panes,
        })
    }

    /// Ends the deletion of channel `id`, holding `cards`, before anything in
    /// it stops, if closing its sessions could not end in deleting it: one of
    /// its panes is also listed elsewhere, or as another session.
    fn refuse_unclosable_channel(&mut self, id: ChannelId, cards: &[CardId]) -> bool {
        let refused = self.channel_holds_sessions(cards)
            && self
                .capture_channel_close(id)
                .is_some_and(|attempt| !self.channel_close_targets_current(id, &attempt));
        if refused {
            self.fail_channel_deletion(
                id,
                "A pane in this channel is also open somewhere else, or is still changing. Nothing was closed. Check the channel's panes, then delete it again.".into(),
            );
        }
        refused
    }

    /// Asks the daemon to close the sessions of channel `id`, being deleted,
    /// and captures what the channel holds so its answer is applied only to
    /// the channel it closed.
    fn close_deleted_channel_sessions(&mut self, id: ChannelId) -> Task<Message> {
        let Some(attempt) = self.capture_channel_close(id) else {
            self.channel_ui.deleting.remove(&id);
            return Task::none();
        };
        let sessions = self.channel_sessions_to_close(&attempt.members);
        // Its sessions run on the channel's device, which alone closes them.
        let endpoint = crate::device::registry().resolve(self.channel_device(id));
        let operation = attempt.operation;
        self.channel_ui.closing.insert(id, attempt);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                close_sessions_retiring_agents(endpoint.map_err(|away| away.to_string())?, sessions)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::ChannelUi(Action::SessionsClosed(id, operation, result))
        })
    }

    fn channel_close_targets_current(&self, id: ChannelId, attempt: &ChannelCloseAttempt) -> bool {
        let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
        else {
            return false;
        };
        if self.workspace_model.identity != attempt.registry
            || channel.project_id != attempt.project
            || attempt.inactive.iter().any(|card| {
                self.card_state(*card)
                    .is_some_and(|state| state.existence.is_open())
            })
        {
            return false;
        }
        // The registry drops a channel's view with the channel: another
        // window deleted it, or removed its project, while this one closed
        // its sessions. A captured shared pane then has no view to be
        // retired from, and is gone with the channel.
        let registry_dropped = self.workspace_model.channel(id).is_none();
        // A close can publish its managed pane tombstone before the worker's
        // receipt arrives. Only that exact source removal may shrink the
        // captured membership; additions, moves and replacements still fail.
        let removed = |card: CardId| {
            attempt.panes.iter().any(|captured| {
                captured.card == card
                    && !self.pane_transfer_pending(card)
                    && !self
                        .durable
                        .channels
                        .iter()
                        .any(|channel| channel.id != id && channel.cards.contains(&card))
                    && self.card_state(card).is_some_and(|current| {
                        let retired_locally =
                            captured.shared.is_none() && !current.existence.is_open();
                        let retired_shared = captured.shared.is_some()
                            && (registry_dropped
                                || self.workspace_model.views.iter().any(|view| {
                                    view.scope == crate::workspace_model::views::Scope::Channel(id)
                                        && view.retired.contains(&card)
                                }))
                            && !self
                                .workspace_model
                                .views
                                .iter()
                                .any(|view| view.panes.iter().any(|pane| pane.id == card));
                        (retired_shared || retired_locally) && captured.still_shows(&current.kind)
                    })
            })
        };
        let mut current = channel
            .cards
            .iter()
            .filter(|card| self.is_channel_content(**card))
            .peekable();
        for original in &attempt.members {
            if current.peek().is_some_and(|next| *next == original) {
                current.next();
            } else if !removed(*original) {
                return false;
            }
        }
        if current.next().is_some() {
            return false;
        }
        attempt.panes.iter().all(|captured| {
            let card = captured.card;
            let mut owners = self.workspace_model.views.iter().flat_map(|view| {
                view.panes
                    .iter()
                    .filter(move |pane| pane.id == card)
                    .map(move |pane| (&view.scope, pane))
            });
            let shared_current = match (owners.next(), owners.next()) {
                (None, None) => captured.shared.is_none() || removed(card),
                (Some((scope, pane)), None) => {
                    *scope == crate::workspace_model::views::Scope::Channel(id)
                        && captured.still_shows(&pane.kind)
                }
                _ => false,
            };
            // The daemon closes the session this window shows, so the registry
            // must not list the pane as another.
            let one_source = captured
                .shared
                .as_ref()
                .is_none_or(|shared| PaneSource::of(shared) == PaneSource::of(&captured.kind));
            one_source
                && shared_current
                && !self.pane_transfer_pending(card)
                && !self
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.id != id && channel.cards.contains(&card))
                && self
                    .card_state(card)
                    .is_some_and(|current| captured.still_shows(&current.kind))
        })
    }

    /// Deletes each of `ids`, whose deletion has nothing left to close. The
    /// registry can refuse to delete a channel it lists, as it does while it
    /// holds a session it could not restore, and a pane torn down here can't
    /// come back. So such a channel stays as it is, its row still deleting,
    /// until the registry answers. The others are this window's to retire.
    fn delete_closed_channels(&mut self, ids: Vec<ChannelId>) -> Task<Message> {
        let mut retired = Vec::new();
        for id in ids {
            let asked = self.workspace_model.channel(id).is_some()
                && !self.channel_ui.was_deleted(id)
                && self.publish_model_edit(ModelEdit::DeleteChannel { id });
            if asked && let Some(deletion) = self.channel_ui.deleting.get_mut(&id) {
                deletion.asked = true;
                deletion.accepted = None;
            } else {
                self.channel_ui.deleting.remove(&id);
                retired.push(id);
            }
        }
        self.retire_channels(&retired, Removal::Here, None)
    }

    /// Registry `registry` deleted channel `id` at `sequence`, as this window
    /// may have asked.
    pub(super) fn note_channel_deletion_accepted(
        &mut self,
        id: ChannelId,
        registry: uuid::Uuid,
        sequence: u64,
    ) {
        if let Some(deletion) = self.channel_ui.deleting.get_mut(&id)
            && deletion.asked
        {
            deletion.accepted = Some((registry, sequence));
        }
    }

    /// Finishes the deletion of channel `id`, whose receipt is installed,
    /// unless a pane of its is neither closed nor listed elsewhere. The
    /// receipt can overtake the edit that moved such a pane away, so the
    /// deletion then waits until the window has observed everything before it
    /// (see [`Self::settled_channel_deletions`]).
    pub(super) fn channel_deletion_accepted(&mut self, id: ChannelId) -> Task<Message> {
        if !self.channel_ui.deletion_asked(id) || self.deletion_leaves_pane_unplaced(id) {
            return Task::none();
        }
        self.finish_delete_channel(id)
    }

    /// Whether channel `id`, which the registry deleted, holds an open pane
    /// the registry had listed in it and that the model says nothing of now.
    fn deletion_leaves_pane_unplaced(&self, id: ChannelId) -> bool {
        use crate::workspace_model::views::Scope;
        let scope = Scope::Channel(id);
        self.durable
            .channels
            .iter()
            .filter(|channel| channel.id == id)
            .flat_map(|channel| &channel.cards)
            .any(|&card| {
                self.card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                    && !self.shared_views.closed.contains(&card)
                    && self.view_listed_pane(&scope, card)
                    && !self.workspace_model.views.iter().any(|view| {
                        view.scope != scope && view.panes.iter().any(|pane| pane.id == card)
                    })
            })
    }

    /// The accepted deletions with nothing more to wait for: the window has
    /// observed everything through the deletion, or has left the registry
    /// that made it and can ask the one it is in, should that list the channel.
    pub(super) fn settled_channel_deletions(&self) -> Vec<ChannelId> {
        self.channel_ui
            .deleting
            .iter()
            .filter(|(id, deletion)| {
                deletion.accepted.is_some_and(|(registry, sequence)| {
                    if registry == self.workspace_model.identity {
                        self.browser_agents.knows_through(sequence)
                    } else {
                        !self.workspace_write_held() || self.workspace_model.channel(**id).is_none()
                    }
                })
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Finishes one of [`Self::settled_channel_deletions`]. A registry that
    /// replaced the one that deleted the channel can list it again, from
    /// another window, and is then asked in turn.
    pub(super) fn finish_settled_deletion(&mut self, id: ChannelId) -> Task<Message> {
        let replaced = self
            .channel_ui
            .deleting
            .get(&id)
            .and_then(|deletion| deletion.accepted)
            .is_some_and(|(registry, _)| registry != self.workspace_model.identity);
        if replaced && self.workspace_model.channel(id).is_some() {
            self.delete_closed_channels(vec![id])
        } else {
            self.finish_delete_channel(id)
        }
    }

    /// The registry refused to delete channel `id`, with `error` saying why.
    /// The channel stays, and its row offers to try again.
    pub(super) fn channel_deletion_refused(
        &mut self,
        id: ChannelId,
        error: String,
    ) -> Task<Message> {
        if !self.channel_ui.deletion_asked(id) {
            return Task::none();
        }
        if self.workspace_model.channel(id).is_none() {
            // Someone else deleted it meanwhile.
            return self.finish_delete_channel(id);
        }
        // The panes closed with its sessions belong to a channel that is
        // still there to reopen them in.
        for view in &self.workspace_model.views {
            if view.scope == crate::workspace_model::views::Scope::Channel(id) {
                for card in view
                    .retired
                    .iter()
                    .chain(view.panes.iter().map(|pane| &pane.id))
                {
                    self.channel_ui.deleted_cards.remove(card);
                }
            }
        }
        self.fail_channel_deletion(id, error);
        Task::none()
    }

    /// Ends the deletion of channel `id`, which stays, and tells of the panes
    /// that are now only in this window. Whether the person asked for it here.
    fn give_up_channel_deletion(&mut self, id: ChannelId) -> bool {
        let Some(deletion) = self.channel_ui.deleting.remove(&id) else {
            return false;
        };
        for card in deletion.kept_here {
            self.report_chat_kept_here(card);
        }
        deletion.requested_here
    }

    /// Notes that `card`, which a view dropped, stays while its channel `id`
    /// is being deleted. Whether such a deletion is under way.
    pub(super) fn keep_during_deletion(&mut self, id: ChannelId, card: CardId) -> bool {
        let Some(deletion) = self.channel_ui.deleting.get_mut(&id) else {
            return false;
        };
        if !deletion.kept_here.contains(&card) {
            deletion.kept_here.push(card);
        }
        true
    }

    /// Ends the deletion of channel `id`, which stays, and says why.
    fn fail_channel_deletion(&mut self, id: ChannelId, error: String) {
        let requested_here = self.give_up_channel_deletion(id);
        let title = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .map(|channel| {
                channel_display_title(channel, self.sidebar_model.project(channel.project_id))
            })
            .unwrap_or(Cow::Borrowed("the channel"));
        self.status = Some(
            TransientNotice::error(
                Raised::asked_if(requested_here),
                format!("Could not delete {title}"),
            )
            .with_workspace_error(error.clone())
            .with_key(NoticeKey::ChannelDelete(id)),
        );
        self.channel_ui.failed.insert(id, error);
        self.refresh_sidebar_channels();
        // Publishes what changed in its panes while it was being deleted.
        self.persist();
    }

    /// Retires a channel the registry deleted for this window. A pane someone
    /// moved to another channel before that is not the deleted channel's.
    pub(super) fn finish_delete_channel(&mut self, id: ChannelId) -> Task<Message> {
        let outliving = self.panes_outliving_channel(id, &self.workspace_model, Removal::Here);
        let retired = self.retire_peer_channel(id, outliving, Removal::Here);
        // Also when the channel had already gone.
        self.channel_ui.deleting.remove(&id);
        retired
    }

    /// Retires a channel the registry removed, leaving `outliving` open.
    pub(super) fn retire_peer_channel(
        &mut self,
        id: ChannelId,
        outliving: OutlivingPanes,
        removal: Removal,
    ) -> Task<Message> {
        let taken_by = self.release_outliving_panes(id, &outliving);
        // It went with the last pane closed here, whose closing decides where
        // the keyboard goes.
        if removal == Removal::Here || (removal == Removal::Unused && self.channel_retiring(id)) {
            self.retire_channels(&[id], removal, taken_by)
        } else {
            self.unasked(|app| app.retire_channels(&[id], removal, taken_by))
        }
    }

    /// The panes of channel `id` that stay open though the registry removed
    /// it. A pane `model` lists elsewhere only had a second home here, as two
    /// windows that each made a channel for the same panes gave it. And when
    /// cagents removes a channel for being empty, a pane this window has open
    /// in it had not reached the registry yet, so nobody meant to close it.
    /// Nor did anybody mean to close a terminal still running that the channel
    /// never listed, such as one started from a shell, which each window shows
    /// in a pane of its own.
    pub(super) fn panes_outliving_channel(
        &self,
        id: ChannelId,
        model: &crate::workspace_model::WorkspaceModel,
        removal: Removal,
    ) -> OutlivingPanes {
        use crate::workspace_model::views::Scope;
        let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
        else {
            return Vec::new();
        };
        let here = |other: ChannelId| {
            (other != id
                && !self.channel_ui.is_deleting(other)
                && self
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.id == other))
            .then_some(other)
        };
        let homes: HashMap<CardId, &Scope> = model
            .views
            .iter()
            .filter(|view| view.scope != Scope::Channel(id))
            .flat_map(|view| view.panes.iter().map(move |pane| (pane.id, &view.scope)))
            .collect();
        // This window's own retirement already looked for open work, and
        // reopening a pane meanwhile brings its channel back.
        let own_retirement = self.channel_retiring(id);
        let unmeant = removal == Removal::Unused && !own_retirement;
        let releases_running =
            matches!(removal, Removal::Unused | Removal::Missing) && !own_retirement;
        let successor = releases_running
            .then(|| match channel.checkout.as_deref() {
                Some(checkout) => {
                    self.channel_for_checkout_besides(id, channel.project_id, checkout)
                }
                None => self.unnamed_main_checkout_channel_besides(Some(id), channel.project_id),
            })
            .flatten();
        let roots = &self.worktree_paths;
        channel
            .cards
            .iter()
            .filter(|&&card| {
                self.is_channel_content(card) && !self.shared_views.closed.contains(&card)
            })
            .filter_map(|&card| {
                let state = self
                    .card_state(card)
                    .filter(|state| state.existence.is_open())?;
                match homes.get(&card) {
                    Some(Scope::Channel(other)) => Some((card, here(*other))),
                    Some(Scope::Worktree { .. }) => Some((card, None)),
                    None => {
                        let unpublished = unmeant
                            && !self.chat_is_unused_default(card)
                            && !self.shared_views.defaults.contains_key(&card)
                            && !self.durable.local_only_cards.contains(&card);
                        let runs_unlisted = releases_running
                            && matches!(&state.kind, CardKind::Terminal(session)
                                if session.continuity.live_proof().is_some())
                            && !self.view_listed_pane(&Scope::Channel(id), card);
                        let has_home = successor.is_some()
                            || self
                                .unchanneled_card_worktree_indexed(state, &roots)
                                .is_some();
                        ((unpublished || runs_unlisted) && has_home).then_some((card, successor))
                    }
                }
            })
            .collect()
    }

    /// Moves `outliving` out of channel `id`, each to the channel that takes
    /// it or back outside any channel, from where [`Self::adopt_strip_cards`]
    /// places it. Says which channel took the first.
    fn release_outliving_panes(
        &mut self,
        id: ChannelId,
        outliving: &[(CardId, Option<ChannelId>)],
    ) -> Option<ChannelId> {
        if outliving.is_empty() {
            return None;
        }
        let released: HashSet<CardId> = outliving.iter().map(|(card, _)| *card).collect();
        self.forget_pending_view_edits(
            &crate::workspace_model::views::Scope::Channel(id),
            &released,
        );
        let durable = Arc::make_mut(&mut self.durable);
        for channel in &mut durable.channels {
            if channel.id == id {
                channel.cards.retain(|card| !released.contains(card));
                continue;
            }
            for (card, taken_by) in outliving {
                if *taken_by == Some(channel.id) && !channel.cards.contains(card) {
                    channel.cards.push(*card);
                }
            }
        }
        self.channel_ui.strip_adoption_pending = true;
        tracing::info!(%id, panes = released.len(), "kept a removed channel's panes open");
        outliving.iter().find_map(|(_, taken_by)| *taken_by)
    }

    /// The registry already removed these identities. Keep any failed
    /// checked cleanup reachable even after the project opens again.
    pub(super) fn delete_project_channels(&mut self, ids: Vec<ChannelId>) -> Task<Message> {
        self.channel_ui.deleted.extend(ids.iter().copied());
        self.channel_ui
            .deferred_project_deletions
            .extend(ids.iter().copied());
        self.delete_channels(ids, false)
    }

    /// Resume checked cleanup once the local blocker clears. A replacement
    /// registry clears `shared`, so its silence cannot authorize cleanup.
    pub(super) fn resume_project_channel_deletions(&mut self) -> Option<Task<Message>> {
        let deferred = &self.channel_ui.deferred_project_deletions;
        // Leaving the channel rebuilds the strip. Let a pane's accepted close
        // commit or release its reservation before changing the strip.
        if deferred.is_empty()
            || self.window_exit.update_prepared
            || self.workspace.pending_close().is_some()
        {
            return None;
        }
        let ready = self
            .durable
            .channels
            .iter()
            .filter(|channel| {
                channel.shared
                    && deferred.contains(&channel.id)
                    && self.channel_deletion_blocker(&channel.cards).is_none()
            })
            .map(|channel| channel.id)
            .collect::<Vec<_>>();
        (!ready.is_empty()).then(|| self.delete_channels(ready, false))
    }

    /// A closing project has already lost its registry channels. Keep local
    /// cleanup available until it succeeds.
    pub(super) fn keeps_registry_removed_channel(&self, id: ChannelId) -> bool {
        self.channel_ui.is_deleting(id)
            || self.channel_ui.was_deleted(id)
            || (self.channel_ui.failed.contains_key(&id)
                && self.durable.channels.iter().any(|channel| {
                    channel.id == id && self.project_ui.closing.contains_key(&channel.project_id)
                }))
    }

    /// Retires channel `id`, which the registry removed, unless this window
    /// is deleting it. Then the deletion finishes it, as this window's own:
    /// removing a project removes its channels there while the window is
    /// still closing their sessions, and retiring one as a peer's deletion
    /// would keep its unsaved work and say another client deleted it.
    pub(super) fn retire_registry_removed_channel(
        &mut self,
        id: ChannelId,
        removal: Removal,
    ) -> Task<Message> {
        if self.keeps_registry_removed_channel(id) {
            return Task::none();
        }
        let withdrawn = self.withdrawn_channel_automation_panes(id, &self.workspace_model);
        self.detach_withdrawn_channel_automation_panes(id, &withdrawn);
        if removal == Removal::Unused {
            self.keep_shown_new_chat(id);
        }
        let outliving = self.panes_outliving_channel(id, &self.workspace_model, removal);
        self.retire_peer_channel(id, outliving, removal)
    }

    /// Goes on in a channel like `id`, which another window found empty and
    /// retired, where this window shows a new chat in it. Such a chat is
    /// published nowhere until something is written, so no other window can
    /// tell that someone is there. Nothing on screen changes.
    fn keep_shown_new_chat(&mut self, id: ChannelId) {
        if self.durable.active_channel != Some(id)
            || self.channel_retiring(id)
            || self.slots_shown()
            || self.workspace_write_held()
        {
            return;
        }
        let Some(left) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            // One of a linked worktree may have gone with the worktree.
            .filter(|channel| {
                channel.checkout.is_none()
                    && channel
                        .cards
                        .iter()
                        .any(|&card| self.chat_is_unused_default(card))
            })
            .cloned()
        else {
            return;
        };
        let Some(next) = self.create_channel(left.project_id, left.title, left.title_source, None)
        else {
            return;
        };
        if let Some(place) = self.channel_places.remove(&id) {
            self.channel_places.insert(next, place);
        }
        let durable = Arc::make_mut(&mut self.durable);
        for channel in &mut durable.channels {
            if channel.id == id {
                channel.cards.clear();
            } else if channel.id == next {
                channel.cards.clone_from(&left.cards);
                channel.focused = left.focused;
            }
        }
        durable.active_channel = Some(next);
    }

    fn retire_channel(&mut self, id: ChannelId, removal: Removal) -> Task<Message> {
        self.retire_channels(&[id], removal, None)
    }

    /// Retires each of `ids` that is still here, then settles the window once
    /// for all of them: however many channels go together, the sidebar is
    /// projected, the workspace saved and its panes swept once. If one was on
    /// screen, the workspace moves to `follow`, or else to its neighbour.
    fn retire_channels(
        &mut self,
        ids: &[ChannelId],
        removal: Removal,
        follow: Option<ChannelId>,
    ) -> Task<Message> {
        let mut retired = false;
        let mut selections = Vec::new();
        let mut freed_utility = false;
        for &id in ids {
            let Some(landing) = self.retire_channel_cards(id, removal, follow) else {
                continue;
            };
            retired = true;
            match landing {
                ChannelLanding::Unmoved => {}
                ChannelLanding::Selected(task) => selections.push(task),
                ChannelLanding::FreedUtility => freed_utility = true,
            }
            // After the reselection: leaving a scope records its camera
            // against the channel it is leaving, including this one.
            self.channel_places.remove(&id);
        }
        if !retired {
            return Task::none();
        }
        // A freed pane now belongs in the worktree strip on screen, which was
        // built without it. Rebuilt once, with every channel's freed panes.
        if freed_utility
            && self.durable.active_channel.is_none()
            && let Some(path) = self.active_workspace.clone()
        {
            selections.push(self.select_worktree(path, false));
        }
        self.refresh_sidebar_channels();
        self.persist();
        selections.extend([
            self.lifecycle_sweep(),
            self.sync_chrome(),
            self.complete_closed_projects(),
        ]);
        Task::batch(selections)
    }

    /// Removes channel `id` and retires the cards that lived only in it,
    /// leaving the window's projection and save to [`Self::retire_channels`].
    /// `None` when the channel is already gone.
    fn retire_channel_cards(
        &mut self,
        id: ChannelId,
        removal: Removal,
        follow: Option<ChannelId>,
    ) -> Option<ChannelLanding> {
        let passive = removal != Removal::Here;
        let index = self
            .durable
            .channels
            .iter()
            .position(|channel| channel.id == id)?;
        self.forget_channel_view(id);
        let was_active = self.durable.active_channel == Some(id);
        let project_id = self.durable.channels[index].project_id;
        // Read while the channel is still listed. Only the active channel has
        // somewhere to land, and only a peer's deletion keeps panes needing a
        // worktree, so a project's channels retiring together don't each
        // search all the others.
        let successor = was_active
            .then(|| follow.or_else(|| self.channel_successor(index).1))
            .flatten();
        let fallback = passive
            .then(|| self.project_primary_worktree(project_id))
            .flatten();
        let focused = self.durable.channels[index].focused;
        let mut retained_scope = None;
        let channel = Arc::make_mut(&mut self.durable).channels.remove(index);
        self.channel_ui.deferred_project_deletions.remove(&id);
        if self.channel_ui.deletion_asked(id) {
            // The registry has answered this window's own deletion.
            self.channel_ui.deleting.remove(&id);
        } else if !self.workspace_write_held() {
            // While reopening, authorized cleanup can project a channel the
            // registry already removed without echoing its deletion to the
            // writer.
            self.publish_model_edit(ModelEdit::DeleteChannel { id });
        }
        self.channel_ui.deleted.insert(id);
        // Only this window's own retirement of an emptied channel is undone by
        // reopening one of its cards; a deletion anywhere is final.
        let own_retirement = self.channel_ui.retiring.remove(&id).is_some();
        if !own_retirement {
            self.channel_ui.emptied.retain(|emptied| emptied.id != id);
        }
        let mut freed_utility = false;
        let mut kept = Vec::new();
        for card in channel.cards {
            // A utility pane outlives the channel it was visiting: it leaves
            // with no channel, which every worktree strip shows, and opening
            // it again from a channel brings it there.
            if !self.is_channel_content(card) {
                freed_utility = true;
                continue;
            }
            // Whoever deleted the channel could not have meant a conversation
            // that never reached its shared view.
            if passive
                && (self.shared_chat_has_local_work(card)
                    || self.chat_runs_unobserved_by_peers(card)
                    || self.editor_holds_unsaved_work(card))
            {
                self.retain_local_pane(card);
                let scope = self
                    .durable
                    .card_scopes
                    .get(&card)
                    .cloned()
                    .or_else(|| self.worktree_owners.get(&card).cloned())
                    .or_else(|| {
                        self.card_state(card)
                            .and_then(|state| self.card_worktree(state))
                            .map(Path::to_path_buf)
                    })
                    .or_else(|| fallback.clone());
                if let Some(scope) = scope {
                    Arc::make_mut(&mut self.durable)
                        .card_scopes
                        .insert(card, scope.clone());
                    self.worktree_owners.insert(card, scope.clone());
                    if focused == Some(card) || retained_scope.is_none() {
                        retained_scope = Some(scope.clone());
                        self.worktree_focus.insert(scope, card);
                    }
                }
                continue;
            }
            if !own_retirement
                && self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
            {
                self.channel_ui.deleted_cards.insert(card);
            }
            if passive {
                self.shared_chat_detach(card);
                // Nothing started in a pane still reopening; its late answer
                // finds nothing to start.
                self.forget_reopening(card);
            } else {
                if self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                {
                    kept.push((card, self.keep_unsent_on_close(card)));
                }
                self.chat_discard(card);
            }
            self.teardown_removed_card(card);
            if let Some(state) = self.card_state_mut(card) {
                state.existence = super::project_ui::removed_existence(removal.reason());
            }
        }
        self.report_kept_chat_work(&kept);
        if retained_scope.is_some() {
            self.status = Some(TransientNotice::warning(
                Raised::Background,
                "A channel was deleted in another window. Your unsaved work and running chats stay in its worktree.",
            ));
        }
        Some(if was_active {
            ChannelLanding::Selected(match retained_scope {
                Some(scope) => self.select_worktree(scope, false),
                None => self.land_after_channel(project_id, successor),
            })
        } else if freed_utility && self.durable.active_channel.is_none() {
            ChannelLanding::FreedUtility
        } else {
            ChannelLanding::Unmoved
        })
    }

    /// The project of the channel at `index`, and the channel the workspace
    /// moves to once it is gone: the project's channel the sidebar draws next
    /// below it, else the one above, so the selection stays in view under a
    /// search or filter. When the sidebar draws neither, the one below it in
    /// rank, or above it when the project's oldest channel is the one going
    /// away. Below means the next lower rank, because the sidebar renders
    /// newest first.
    fn channel_successor(&self, index: usize) -> (ProjectId, Option<ChannelId>) {
        let leaving = &self.durable.channels[index];
        (leaving.project_id, self.channel_nearest(leaving, |_| true))
    }

    /// The nearest channel to `leaving` that shows a tab, where the workspace
    /// goes when `leaving` shows none.
    pub(in crate::app) fn nearest_channel_with_a_tab(
        &self,
        leaving: &ProjectChannel,
    ) -> Option<ChannelId> {
        self.channel_nearest(leaving, |channel| self.channel_shows_a_tab(channel))
    }

    fn channel_nearest(
        &self,
        leaving: &ProjectChannel,
        suits: impl Fn(&ProjectChannel) -> bool,
    ) -> Option<ChannelId> {
        let internal = self.unlisted_channels();
        let stays = |channel: &ProjectChannel| {
            channel.id != leaving.id
                && channel.project_id == leaving.project_id
                && !self.channel_ui.is_deleting(channel.id)
                && !internal.contains(&channel.id)
                && suits(channel)
        };
        let rows = self.visible_sidebar_rows();
        let shown = || {
            rows.iter().enumerate().filter_map(|(at, row)| match row {
                crate::sidebar::SelectionRow::Channel(id) => self
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.id == *id && stays(channel))
                    .then_some((at, *id)),
                _ => None,
            })
        };
        let neighbour = rows
            .iter()
            .position(|row| *row == crate::sidebar::SelectionRow::Channel(leaving.id))
            .and_then(|leaving_at| {
                shown()
                    .find(|(at, _)| *at > leaving_at)
                    .or_else(|| shown().filter(|(at, _)| *at < leaving_at).last())
            });
        if let Some((_, id)) = neighbour {
            return Some(id);
        }
        let mut below = None::<&ProjectChannel>;
        let mut above = None::<&ProjectChannel>;
        for channel in self
            .durable
            .channels
            .iter()
            .filter(|channel| stays(channel))
        {
            if channel.ordinal <= leaving.ordinal {
                if below.is_none_or(|best| channel.ordinal > best.ordinal) {
                    below = Some(channel);
                }
            } else if above.is_none_or(|best| channel.ordinal < best.ordinal) {
                above = Some(channel);
            }
        }
        below.or(above).map(|channel| channel.id)
    }

    /// The channels the daemon keeps for automations' own sessions, such as
    /// the Permission reviewer's. They hold its instructions, which quote
    /// other sessions, not the person's work, so no list of channels shows
    /// them and the workspace never stays in one.
    pub(super) fn internal_channels(&self) -> HashSet<ChannelId> {
        self.workspace_model
            .channels
            .iter()
            .filter(|channel| channel.internal)
            .map(|channel| channel.id)
            .collect()
    }

    /// Whether the currently active channel is marked internal in the shared
    /// workspace model.
    pub(super) fn active_channel_is_internal(&self) -> bool {
        self.durable.active_channel.is_some_and(|active| {
            self.workspace_model
                .channels
                .iter()
                .any(|channel| channel.id == active && channel.internal)
        })
    }

    /// Whether the window still shows a channel the model now marks
    /// internal, in a sidebar row or as the channel it is in, as a window
    /// restored from before the mark does until its first snapshot is
    /// reconciled: absorbing that channel changes nothing else the window
    /// keeps, so this alone says the sidebar and selection are out of date.
    pub(super) fn shows_internal_channel(&self) -> bool {
        let internal = self.internal_channels();
        !internal.is_empty()
            && (self
                .durable
                .active_channel
                .is_some_and(|active| internal.contains(&active))
                || self
                    .sidebar_model
                    .projects
                    .iter()
                    .flat_map(|project| &project.channels)
                    .any(|channel| internal.contains(&channel.id)))
    }

    /// Leaves an internal channel the workspace was left in, such as one
    /// selected before the daemon marked it, for the channel the sidebar
    /// draws beside where its row would be.
    pub(super) fn leave_internal_channel(&mut self) -> Task<Message> {
        let Some(index) = self.durable.active_channel.and_then(|active| {
            self.workspace_model
                .channels
                .iter()
                .any(|channel| channel.id == active && channel.internal)
                .then(|| {
                    self.durable
                        .channels
                        .iter()
                        .position(|channel| channel.id == active)
                })
                .flatten()
        }) else {
            return Task::none();
        };
        let (project_id, successor) = self.channel_successor(index);
        self.unasked(|app| app.land_after_channel(project_id, successor))
    }

    /// A scope that is going away cannot stay selected, and the workspace has
    /// to land on something the user can still reach.
    fn land_after_channel(
        &mut self,
        project_id: ProjectId,
        successor: Option<ChannelId>,
    ) -> Task<Message> {
        match successor {
            Some(next) => self.select_channel(next),
            None => match self.project_primary_worktree(project_id) {
                Some(path) => self.select_worktree(path, false),
                None => {
                    Arc::make_mut(&mut self.durable).active_channel = None;
                    Task::none()
                }
            },
        }
    }

    /// Where a project's workspace falls back to when no channel is selected.
    fn project_primary_worktree(&self, project_id: ProjectId) -> Option<PathBuf> {
        self.sidebar_model
            .project(project_id)
            .map(super::worktree_ui::project_main_checkout)
    }

    pub(super) fn channel_dialog_view(&self) -> Option<Element<'_, Message>> {
        let dialog = self.channel_ui.dialog.as_ref()?;
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::title(format!("Delete \u{201c}{}\u{201d}?", dialog.title)).into(),
            super::notice_body(closing_note(
                1,
                dialog.consent.chats(),
                dialog.consent.terminals(),
            )),
        ];
        let working = dialog.consent.working_agents(&self.sidebar_state);
        rows.extend(self.stopped_cards(&working).map(super::notice_warning));
        if let Some(kept) = &dialog.kept {
            rows.push(design::caption(kept.as_str()).into());
        }
        if let Some(unsaved) = unsaved_editors_notice(&dialog.consent.unsaved, 1) {
            rows.push(super::notice_warning(unsaved));
        }
        if dialog.changed {
            rows.push(
                widget::text::body(
                    "The channel changed while this was open. Review what it holds now.",
                )
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
            );
        }
        if let Some(failure) = &dialog.failure {
            rows.push(super::notice_body(format!(
                "The last attempt failed: {failure}"
            )));
        }
        if let Some(reason) = self.workspace_write_hold_reason() {
            rows.push(design::caption(reason).into());
        }
        let actions = super::dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(cancel_id())
                .on_press(Message::ChannelUi(Action::Dismiss)),
            crate::ui_controls::button::destructive("Delete channel")
                .instead("Retry delete", dialog.failure.is_some())
                .id(confirm_id())
                .on_press_maybe(
                    (!self.workspace_write_held())
                        .then_some(Message::ChannelUi(Action::ConfirmDelete)),
                ),
        );
        // A long failure or list of unsaved editors scrolls; the answers stay
        // in reach.
        Some(super::dialog_ui::confirmation_surface(
            QUESTION,
            widget::column::with_children(rows).spacing(space::M),
            actions,
            480.0,
        ))
    }
    pub(super) fn channel_needs_name(&self, card: CardId) -> bool {
        self.durable.channels.iter().any(|channel| {
            (channel.title.is_empty() || !channel.title_source.is_given())
                && self.channel_primary_chat(channel) == Some(card)
        })
    }

    /// Whether `card` is the primary chat of a channel with no name, which
    /// its conversation may fill. An empty title is unnamed whatever its
    /// source: a new channel starts empty and manual, and the reader names a
    /// channel only with a title (see `channel_is_named`).
    pub(super) fn channel_lacks_name(&self, card: CardId) -> bool {
        self.durable.channels.iter().any(|channel| {
            channel.title.is_empty() && self.channel_primary_chat(channel) == Some(card)
        })
    }

    pub(super) fn suggest_channel_title(
        &mut self,
        card: CardId,
        title: String,
        source: crate::model::ChannelTitleSource,
    ) -> bool {
        let Some(index) = self.durable.channels.iter().position(|channel| {
            channel.title_source.accepts_refresh(&channel.title, source)
                && self.channel_primary_chat(channel) == Some(card)
                && (channel.title != title || channel.title_source != source)
        }) else {
            return false;
        };
        let id = self.durable.channels[index].id;
        let Some(CardKind::Chat(observed)) = self.card_state(card).map(|state| &state.kind) else {
            return false;
        };
        let Some(view) = self.workspace_model.views.iter().find(|view| {
            view.scope == crate::workspace_model::views::Scope::Channel(id)
                && view.primary_chat() == Some(card)
                && view.panes.iter().any(|pane| {
                    pane.id == card && super::chat_ui::chat_can_name_pane(observed, &pane.kind)
                })
        }) else {
            return false;
        };
        if self.workspace_write_held() {
            if let (Some(channel), Some(card_state)) =
                (self.workspace_model.channel(id), self.card_state(card))
                && self
                    .channel_ui
                    .deferred_titles
                    .get(&card)
                    .is_none_or(|deferred| {
                        deferred
                            .title_source
                            .accepts_refresh(&deferred.title, source)
                    })
            {
                let deferred = DeferredChannelTitle {
                    home: crate::workspace_model::ChannelIncarnation {
                        registry: self.workspace_model.identity,
                        channel: id,
                        creation_ordinal: channel.ordinal,
                    },
                    source: card_state.kind.clone(),
                    title,
                    title_source: source,
                };
                self.channel_ui.deferred_titles.insert(card, deferred);
            }
            return false;
        }
        let expected_revision = view.revision;
        // The name shown may be that of an agent stopped in a terminal left of
        // the chat, which only the daemon can tell. Its answer renames the row.
        let shows = self.durable.channels[index].title.is_empty()
            || view.leading_terminals().next().is_none();
        if shows {
            let channel = &mut Arc::make_mut(&mut self.durable).channels[index];
            channel.title.clone_from(&title);
            channel.title_source = source;
        }
        self.publish_model_edit(ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision,
            title,
            source,
        });
        if shows {
            self.refresh_sidebar_channels();
            self.persist();
        }
        true
    }

    /// Refresh cached rows after state changes, never during rendering.
    pub(super) fn refresh_sidebar_channels(&mut self) {
        self.refresh_sidebar_channels_inner(None, true);
    }

    /// Refreshes channel rows without running [`Self::refresh_chat_rows`], for
    /// callers that refresh those rows immediately afterward once worktree
    /// pane ownership has been reconciled.
    pub(super) fn refresh_sidebar_channels_for_project(&mut self) {
        self.refresh_sidebar_channels_inner(None, false);
    }

    /// Refreshes channel rows, retained attention, and chat rows at a shared
    /// `now` timestamp while computing `window_facts()` only once.
    pub(super) fn refresh_sidebar_status_at(&mut self, now: u64) {
        let window_facts = self.refresh_sidebar_channels_inner(Some(now), false);
        self.sidebar_state
            .prune_retained_attention(&self.sidebar_model);
        self.refresh_chat_rows_with(now, Some(&window_facts));
    }

    /// Refreshes sidebar status incrementally for `cards` alone when workspace
    /// structure, channels, projects, and time-sensitive schedule/background
    /// thresholds are unchanged; falls back transparently to
    /// [`Self::refresh_sidebar_status_at`] whenever any invariant could differ.
    pub(super) fn refresh_sidebar_status_for_cards(&mut self, cards: &[CardId], now: u64) {
        if !self.try_refresh_sidebar_status_for_cards(cards, now) {
            self.note_chat_readings();
            self.refresh_sidebar_status_at(now);
        }
    }

    fn try_refresh_sidebar_status_for_cards(&mut self, cards: &[CardId], now: u64) -> bool {
        if cards.is_empty() || cards.len() > 8 {
            return false;
        }
        let among_bots = self.shown_bot_place().is_some();
        let has_bots =
            !self.automation_ui.summaries().is_empty() || !self.sidebar_model.bots.is_empty();
        let projects_revision = sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        let cache = &self.channel_ui.sidebar_cache;
        if !cache.rows_populated
            || cache.durable_source.strong_count() == 0
            || cache.durable_source.as_ptr() != Arc::as_ptr(&self.durable)
            || cache.projects_revision != projects_revision
            || cache.registry != self.workspace_model.identity
            || cache.allow_previews != self.settings.notifications.message_previews
            || cache.among_bots != among_bots
            || cache.active_channel != self.durable.active_channel
            || cache.strip_generation != self.workspace_view_generation
            || cache.has_bots
            || has_bots
            || cache.has_unlisted_channels
            || !self.channel_ui.failed.is_empty()
            || !self.channel_ui.deleting.is_empty()
            || !self.card_indices.is_current(&self.durable.cards)
            || !self.notification_ui.unfinished.is_empty()
            || !self.notification_ui.refused_starts.is_empty()
            || self.has_usage_waits()
            || self.sidebar_state.has_any_failures()
            || self.sidebar_state.has_any_usage_waits()
            || self.sidebar_state.has_any_backgrounds()
            || self.sidebar_state.has_any_retained_attention()
            || self
                .channel_ui
                .schedule_changes_at
                .is_some_and(|at| now >= at)
            || self
                .channel_ui
                .row_schedule_changes_at
                .is_some_and(|at| now >= at)
        {
            return false;
        }
        // Every changed card must be an open chat held by listed channel(s)
        // whose conversation is not aliased across multiple open cards.
        let mut slots = Vec::<ChannelSlot>::new();
        for &card_id in cards {
            if cache.shared_session_cards.contains(&card_id) {
                return false;
            }
            let Some(state) = self.card_state(card_id) else {
                return false;
            };
            if !state.existence.is_open() || !matches!(state.kind, CardKind::Chat(_)) {
                return false;
            }
            let Some(card_slots) = cache.card_channels.get(&card_id) else {
                return false;
            };
            if card_slots.is_empty() {
                return false;
            }
            for &slot in card_slots {
                if !slots.iter().any(|existing| {
                    existing.project_index == slot.project_index
                        && existing.row_index == slot.row_index
                }) {
                    slots.push(slot);
                }
            }
        }
        // Verify slot bounds before mutating anything.
        for &slot in &slots {
            let Some(channel) = self.durable.channels.get(slot.durable_index) else {
                return false;
            };
            let Some(project) = self.sidebar_model.projects.get(slot.project_index) else {
                return false;
            };
            let Some(row) = project.channels.get(slot.row_index) else {
                return false;
            };
            if row.id != channel.id {
                return false;
            }
        }

        #[cfg(test)]
        super::terminal_output_tests::record_sidebar_refresh();
        #[cfg(test)]
        super::terminal_output_tests::record_incremental_sidebar_refresh();

        self.sidebar_state
            .set_channel_selected(self.durable.active_channel.is_some() || among_bots);
        self.sidebar_state.set_among_bots(among_bots);
        self.note_chat_readings_for_cards(cards);
        self.mark_stopping_for_cards(cards);
        let panes_changed = self
            .sidebar_state
            .refresh_attention_projection_returning_panes_changed(
                &self.durable,
                &self.sidebar_model.projects,
            );
        if panes_changed {
            self.refresh_attention_card_rows();
            self.channel_ui.sidebar_cache.projects_revision =
                sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        }

        let active_order = slots
            .iter()
            .any(|slot| {
                self.durable
                    .channels
                    .get(slot.durable_index)
                    .is_some_and(|channel| self.durable.active_channel == Some(channel.id))
            })
            .then(|| self.active_channel_order())
            .flatten();
        let allow_previews = self.settings.notifications.message_previews;
        let previews = &self.notification_ui.previews;
        let state = &self.sidebar_state;
        let mut changed_rows = Vec::new();
        let mut schedule_updates = Vec::<(ChannelId, Option<u64>)>::new();
        let mut affected_projects = Vec::<ProjectId>::new();

        for &slot in &slots {
            let channel = &self.durable.channels[slot.durable_index];
            let project = &self.sidebar_model.projects[slot.project_index];
            let existing = &project.channels[slot.row_index];
            if !affected_projects.contains(&project.id) {
                affected_projects.push(project.id);
            }
            let panes = match &active_order {
                Some((active, order)) if *active == channel.id => order.as_slice(),
                _ => channel.cards.as_slice(),
            };
            let mut conversations = BTreeMap::<_, sidebar::AttentionSummary>::new();
            let mut chats = 0;
            let mut without_a_tab = 0;
            let mut has_panes = false;
            let mut members = sidebar::ChannelMembers::default();
            let mut schedules = Vec::new();
            let mut last_active = Vec::new();
            let mut notification_preview: Option<&super::notification_ui::Preview> = None;
            let mut owned_window_facts = Vec::new();

            for id in panes {
                let Some(card) = self
                    .card_state(*id)
                    .filter(|card| card.existence.is_open() && !card.kind.is_utility())
                else {
                    continue;
                };
                has_panes = true;
                if allow_previews && state.has_card_update(*id) {
                    let session = match &card.kind {
                        CardKind::Chat(session) => Some(session.id),
                        CardKind::Terminal(session) => Some(session.id),
                        _ => None,
                    };
                    if let Some(preview) = session.and_then(|session| previews.get(&session))
                        && notification_preview.is_none_or(|known| preview.rank < known.rank)
                    {
                        notification_preview = Some(preview);
                    }
                }
                let counted = self.row_counts(channel, *id);
                if matches!(&card.kind, CardKind::Chat(_))
                    || matches!(&card.kind, CardKind::Terminal(session)
                        if crate::agent::Provider::recognize_launch(&session.launch).is_some())
                    || state.card_activity(*id).is_some()
                {
                    if counted {
                        chats += 1;
                    } else if self.is_put_away(*id) {
                        without_a_tab += 1;
                    }
                }
                if let Some(fact) = self.window_fact_for_card(card.id, now) {
                    owned_window_facts.push(fact);
                }
                last_active.extend(self.last_active(card));
                let attention = state.card_attention(*id);
                if matches!(&card.kind, CardKind::Chat(_))
                    && let Some(schedule) = state.card_schedule(*id)
                {
                    schedules.push(schedule);
                }
                let member = counted.then(|| self.channel_member(card)).flatten();
                match member {
                    Some(member @ sidebar::ChannelMember::Agent(..)) if members.agents() == 0 => {
                        members.add_lead(member);
                    }
                    Some(member) => members.add(member),
                    None => {}
                }
                if attention != sidebar::AttentionSummary::default() {
                    let resource = match &card.kind {
                        CardKind::Chat(session) => (0, session.id.as_uuid()),
                        CardKind::Terminal(session) => (0, session.id.as_uuid()),
                        _ => (1, card.id.as_uuid()),
                    };
                    conversations.entry(resource).or_default().union(attention);
                }
            }
            let mut attention = sidebar::AttentionSummary::default();
            for conversation in conversations.into_values() {
                attention.add(conversation);
            }
            let activity = attention.activity();
            let unread = attention.unread != 0;
            let unfinished = sidebar::Unfinished::of(owned_window_facts.iter());
            let last_active = latest_of(last_active);
            let scheduled = super::chat_ui::schedule_row_headline(schedules.iter().copied(), now);
            let channel_at = schedules
                .iter()
                .filter_map(|schedule| super::chat_ui::schedule_changes_at(schedule, now))
                .min();
            schedule_updates.push((channel.id, channel_at));
            let notification_preview = notification_preview
                .filter(|_| unread)
                .map(|preview| &preview.text);
            let unchanged = existing.activity == activity
                && existing.unread == unread
                && existing.attention == attention
                && existing.chats == chats
                && existing.without_a_tab == without_a_tab
                && existing.has_panes == has_panes
                && existing.members == members
                && existing.notification_preview.as_ref() == notification_preview
                && existing.scheduled == scheduled
                && existing.unfinished == unfinished
                && existing.background.is_none()
                && existing.last_active == last_active;
            if !unchanged {
                let mut updated = existing.clone();
                updated.activity = activity;
                updated.unread = unread;
                updated.attention = attention;
                updated.chats = chats;
                updated.without_a_tab = without_a_tab;
                updated.has_panes = has_panes;
                updated.members = members;
                updated.notification_preview = notification_preview.cloned();
                updated.scheduled = scheduled;
                updated.unfinished = unfinished;
                updated.background = None;
                updated.last_active = last_active;
                changed_rows.push((slot.project_index, slot.row_index, updated));
            }
        }

        if !changed_rows.is_empty() {
            let projects = &mut *self.sidebar_model.projects;
            for (project_index, row_index, row) in changed_rows {
                projects[project_index].channels[row_index] = row;
            }
            self.channel_ui.sidebar_cache.projects_revision =
                sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        }

        let mut schedule_map_changed = false;
        for (channel_id, at) in schedule_updates {
            let current = self
                .channel_ui
                .sidebar_cache
                .channel_schedule_changes_at
                .get(&channel_id)
                .copied();
            if current != at {
                schedule_map_changed = true;
                match at {
                    Some(at) => {
                        self.channel_ui
                            .sidebar_cache
                            .channel_schedule_changes_at
                            .insert(channel_id, at);
                    }
                    None => {
                        self.channel_ui
                            .sidebar_cache
                            .channel_schedule_changes_at
                            .remove(&channel_id);
                    }
                }
            }
        }
        if schedule_map_changed {
            self.channel_ui.schedule_changes_at = self
                .channel_ui
                .sidebar_cache
                .channel_schedule_changes_at
                .values()
                .copied()
                .min();
        }

        // Lazily populate `project_chat_cards` once per structural revision so
        // full projections pay nothing until a single-card status update runs.
        if self.channel_ui.sidebar_cache.project_chat_cards.is_none() {
            let mut by_project = HashMap::<ProjectId, Vec<CardId>>::new();
            let cache = &self.channel_ui.sidebar_cache;
            for &card_id in &cache.open_chats {
                let Some(CardKind::Chat(session)) =
                    self.card_state(card_id).map(|state| &state.kind)
                else {
                    continue;
                };
                if let Some(holder) = cache.conversation_channel_project.get(&session.id) {
                    if let Some(project_id) = holder {
                        by_project.entry(*project_id).or_default().push(card_id);
                    }
                } else if let Some(project_id) = self.sidebar_state.loose_chat_project(
                    card_id,
                    &self.durable,
                    &self.sidebar_model.projects,
                ) {
                    by_project.entry(project_id).or_default().push(card_id);
                }
            }
            for cards in by_project.values_mut() {
                cards.sort_unstable();
            }
            self.channel_ui.sidebar_cache.project_chat_cards = Some(by_project);
        }

        // Patch only the affected `ChatRow::Project(project_id)` entries.
        let project_chat_cards = self.channel_ui.sidebar_cache.project_chat_cards.take();
        let has_schedules = self.sidebar_state.has_any_schedules();
        let has_last_active = self.has_last_active();
        let mut row_schedule_map_changed = false;
        for project_id in affected_projects {
            let row = sidebar::ChatRow::Project(project_id);
            let project_cards: &[CardId] = project_chat_cards
                .as_ref()
                .and_then(|map| map.get(&project_id))
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let (row_schedule, row_schedule_at) = if has_schedules {
                let mut schedules = Vec::new();
                for &card_id in project_cards {
                    if let Some(schedule) = self.sidebar_state.card_schedule(card_id) {
                        schedules.push(schedule);
                    }
                }
                let at = schedules
                    .iter()
                    .filter_map(|schedule| super::chat_ui::schedule_changes_at(schedule, now))
                    .min();
                let headline =
                    super::chat_ui::schedule_row_headline(schedules, now).map(Arc::<str>::from);
                (headline, at)
            } else {
                (None, None)
            };
            self.sidebar_state.set_row_schedule_entry(row, row_schedule);
            let prev_at = self
                .channel_ui
                .sidebar_cache
                .row_schedule_changes_at_by_row
                .get(&row)
                .copied();
            if prev_at != row_schedule_at {
                row_schedule_map_changed = true;
                match row_schedule_at {
                    Some(at) => {
                        self.channel_ui
                            .sidebar_cache
                            .row_schedule_changes_at_by_row
                            .insert(row, at);
                    }
                    None => {
                        self.channel_ui
                            .sidebar_cache
                            .row_schedule_changes_at_by_row
                            .remove(&row);
                    }
                }
            }

            let mut facts = Vec::new();
            for &card_id in project_cards {
                if let Some(fact) = self.window_fact_for_card(card_id, now) {
                    facts.push(fact);
                }
            }
            let row_unfinished = sidebar::Unfinished::of(facts.iter());
            self.sidebar_state
                .set_row_unfinished_entry(row, row_unfinished);

            let row_last_active = if has_last_active {
                let mut times = Vec::new();
                for &card_id in project_cards {
                    if let Some(card) = self.card_state(card_id)
                        && let Some(time) = self.last_active(card)
                    {
                        times.push(time);
                    }
                }
                if times.is_empty() {
                    None
                } else {
                    latest_of(times)
                }
            } else {
                None
            };
            self.sidebar_state
                .set_row_last_active_entry(row, row_last_active);
        }
        self.channel_ui.sidebar_cache.project_chat_cards = project_chat_cards;
        if row_schedule_map_changed {
            self.channel_ui.row_schedule_changes_at = self
                .channel_ui
                .sidebar_cache
                .row_schedule_changes_at_by_row
                .values()
                .copied()
                .min();
        }
        true
    }

    fn refresh_sidebar_channels_inner(
        &mut self,
        now: Option<u64>,
        refresh_rows: bool,
    ) -> BTreeMap<CardId, crate::chat::unfinished::Fact> {
        #[cfg(test)]
        super::terminal_output_tests::record_sidebar_refresh();
        let among_bots = self.shown_bot_place().is_some();
        self.sidebar_state
            .set_channel_selected(self.durable.active_channel.is_some() || among_bots);
        self.sidebar_state.set_among_bots(among_bots);
        self.sync_failures();
        self.mark_usage_waits();
        self.mark_stopping();
        self.refresh_attention_projection();
        self.sync_bot_news();
        self.follow_bot_projects();
        let window_facts = self.window_facts();
        let registry = self.workspace_model.identity;
        let durable = &self.durable;
        let mut cards = HashMap::new();
        let mut open_chats = Vec::new();
        let mut session_owners = HashMap::<TerminalId, CardId>::new();
        let mut shared_session_cards = HashSet::new();
        for card in durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && !card.kind.is_utility())
        {
            cards.entry(card.id).or_insert(card);
            if matches!(card.kind, CardKind::Chat(_)) {
                open_chats.push(card.id);
            }
            if let Some(session) = super::notification_ui::card_session(card) {
                if let Some(&first) = session_owners.get(&session) {
                    if first != card.id {
                        shared_session_cards.insert(first);
                        shared_session_cards.insert(card.id);
                    }
                } else {
                    session_owners.insert(session, card.id);
                }
            }
        }
        let previews = &self.notification_ui.previews;
        let allow_previews = self.settings.notifications.message_previews;
        // One pass groups channels by project, keeping the durable vector's
        // order, so the refresh stays linear in channels and cards. An
        // internal channel gets no row.
        let internal = self.unlisted_channels();
        let has_unlisted_channels = !internal.is_empty();
        let mut project_channels = HashMap::<_, Vec<_>>::new();
        let mut conversation_channel_project = HashMap::<TerminalId, Option<ProjectId>>::new();
        for (durable_index, channel) in durable.channels.iter().enumerate() {
            for id in &channel.cards {
                if let Some(session) = cards
                    .get(id)
                    .and_then(|card| super::notification_ui::card_session(card))
                {
                    let holder = conversation_channel_project
                        .entry(session)
                        .or_insert(Some(channel.project_id));
                    if *holder != Some(channel.project_id) {
                        *holder = None;
                    }
                }
            }
            if !internal.contains(&channel.id) {
                project_channels
                    .entry(channel.project_id)
                    .or_default()
                    .push((durable_index, channel));
            }
        }
        // A failure outlives nothing: a channel that has gone since, however
        // it went, has nothing left to retry.
        if !self.channel_ui.failed.is_empty() {
            let live = durable
                .channels
                .iter()
                .map(|channel| channel.id)
                .collect::<HashSet<_>>();
            self.channel_ui.failed.retain(|id, _| live.contains(id));
        }
        let positions = durable
            .channels
            .iter()
            .enumerate()
            .map(|(position, channel)| (channel.id, position))
            .collect::<HashMap<_, _>>();
        self.channel_ui.same_names.replace(
            project_channels
                .values()
                .flatten()
                .map(|(_, channel)| *channel)
                .filter(|channel| !channel.title.is_empty() && !channel.title_source.is_given())
                .map(|channel| (channel.id, (channel.project_id, channel.title.clone())))
                .collect(),
        );
        self.channel_ui
            .same_names
            .renumber(|id| positions.get(id).copied().unwrap_or(usize::MAX));
        // The active channel's strip can run ahead of its saved card list: a
        // pane inserted mid-strip is appended there until the next save. Its
        // panes are read in strip order, so the leftmost agent leads at once.
        let active_order = self.active_channel_order();
        let channel_ui = &self.channel_ui;
        let state = &self.sidebar_state;
        // A row's loop mark says when a run comes next, so the rows are
        // projected again when what one says would change by itself.
        let now = now.unwrap_or_else(|| crate::chat::now_ms().unwrap_or_default());
        let mut schedule_changes_at = None::<u64>;
        let mut channel_schedule_changes_at = HashMap::new();
        let mut card_channels = HashMap::<CardId, Vec<ChannelSlot>>::new();
        // The rows are compared through a shared borrow and written only
        // where they differ: a mutable borrow takes a new revision, and the
        // navigation list deep-compares every project on a frame after one.
        // Most projections change no row, so most take none.
        let mut changed_rows = Vec::new();
        let mut row_counts = Vec::new();
        // Where each session is open, which names an untitled agent on the
        // Work board.
        let mut places = HashMap::new();
        for (position, project) in self.sidebar_model.projects.iter().enumerate() {
            // One primary-branch lookup and placeholder per project refresh,
            // regardless of how many unnamed channels it contains.
            let primary_branch = primary_branch_name(project);
            let unnamed = default_channel_title(Some(project));
            // Shared by the project's channels that have a checkout, so none
            // walks all its worktrees alone.
            let mut worktree_paths = None;
            let mut index = 0;
            // Built in the durable vector's own order, which is the registry's
            // ascending creation ranks. Display order is not decided here:
            // `sidebar::channels_in_display_order` owns it, one named ordering
            // helper per row kind beside the one the worktree rows use.
            for (durable_index, channel) in project_channels
                .get(&project.id)
                .into_iter()
                .flatten()
                .copied()
            {
                let slot = ChannelSlot {
                    project_index: position,
                    row_index: index,
                    durable_index,
                };
                let title = if channel.title.is_empty() {
                    Cow::Borrowed(unnamed.as_ref())
                } else {
                    Cow::Borrowed(channel_ui.same_names.shown(channel.id, &channel.title))
                };
                let selected = durable.active_channel == Some(channel.id);
                let deletion = channel_ui.row_deletion(channel.id);
                let mut conversations = BTreeMap::<_, sidebar::AttentionSummary>::new();
                let mut chats = 0;
                let mut without_a_tab = 0;
                let mut has_panes = false;
                let mut members = sidebar::ChannelMembers::default();
                let mut schedules = Vec::new();
                let mut unfinished = Vec::new();
                let mut backgrounds = Vec::new();
                let mut last_active = Vec::new();
                let mut notification_preview: Option<&super::notification_ui::Preview> = None;
                let mut session_channel_title = None;
                let panes = match &active_order {
                    Some((active, order)) if *active == channel.id => order.as_slice(),
                    _ => channel.cards.as_slice(),
                };
                for (pane, id) in panes.iter().enumerate() {
                    // A visiting utility pane is not what the channel holds.
                    let Some(card) = cards.get(id) else {
                        continue;
                    };
                    card_channels.entry(*id).or_default().push(slot);
                    has_panes = true;
                    // Focus also takes the first channel in durable order.
                    if let Some(session) = super::notification_ui::card_session(card) {
                        places
                            .entry(session)
                            .or_insert_with(|| crate::work_ui::SessionPlace {
                                channel: Arc::clone(
                                    session_channel_title
                                        .get_or_insert_with(|| Arc::from(title.as_ref())),
                                ),
                                position: pane,
                            });
                    }
                    if allow_previews && state.has_card_update(*id) {
                        let session = match &card.kind {
                            CardKind::Chat(session) => Some(session.id),
                            CardKind::Terminal(session) => Some(session.id),
                            _ => None,
                        };
                        if let Some(preview) = session.and_then(|session| previews.get(&session))
                            && notification_preview.is_none_or(|known| preview.rank < known.rank)
                        {
                            notification_preview = Some(preview);
                        }
                    }
                    let counted = self.row_counts(channel, *id);
                    if matches!(&card.kind, CardKind::Chat(_))
                        || matches!(&card.kind, CardKind::Terminal(session)
                            if crate::agent::Provider::recognize_launch(&session.launch).is_some())
                        || state.card_activity(*id).is_some()
                    {
                        if counted {
                            chats += 1;
                        } else if self.is_put_away(*id) {
                            without_a_tab += 1;
                        }
                    }
                    let window = window_facts.get(&card.id);
                    unfinished.extend(self.notification_ui.unfinished.fact_beside(card, window));
                    unfinished.extend(window);
                    backgrounds.extend(state.card_background(*id));
                    last_active.extend(self.last_active(card));
                    let attention = state.card_attention(*id);
                    // Only a chat's connection reports a schedule, so one
                    // left from a chat since handed to a terminal is stale.
                    if matches!(&card.kind, CardKind::Chat(_))
                        && let Some(schedule) = state.card_schedule(*id)
                    {
                        schedules.push(schedule);
                    }
                    let member = counted.then(|| self.channel_member(card)).flatten();
                    // The row's mark is the leftmost agent pane, the one the
                    // user reads the channel by in its pane strip; the cards
                    // are in pane order. Who needs the user is still told
                    // at the row's end, and the badge still counts every tab.
                    match member {
                        Some(member @ sidebar::ChannelMember::Agent(..))
                            if members.agents() == 0 =>
                        {
                            members.add_lead(member);
                        }
                        Some(member) => members.add(member),
                        None => {}
                    }
                    if attention != sidebar::AttentionSummary::default() {
                        let resource = match &card.kind {
                            CardKind::Chat(session) => (0, session.id.as_uuid()),
                            CardKind::Terminal(session) => (0, session.id.as_uuid()),
                            _ => (1, card.id.as_uuid()),
                        };
                        conversations.entry(resource).or_default().union(attention);
                    }
                }
                let mut attention = sidebar::AttentionSummary::default();
                for conversation in conversations.into_values() {
                    attention.add(conversation);
                }
                let activity = attention.activity();
                let unread = attention.unread != 0;
                let unfinished = sidebar::Unfinished::of(unfinished);
                let background = sidebar::background_line(backgrounds, now);
                let last_active = latest_of(last_active);
                let scheduled =
                    super::chat_ui::schedule_row_headline(schedules.iter().copied(), now);
                if let Some(at) = schedules
                    .iter()
                    .filter_map(|schedule| super::chat_ui::schedule_changes_at(schedule, now))
                    .min()
                {
                    channel_schedule_changes_at.insert(channel.id, at);
                    schedule_changes_at =
                        Some(schedule_changes_at.map_or(at, |known| known.min(at)));
                }
                let notification_preview = notification_preview
                    .filter(|_| unread)
                    .map(|preview| &preview.text);
                let linked = channel.checkout.as_deref().and_then(|checkout| {
                    self.project_worktree_at(project, checkout, &mut worktree_paths)
                });
                let checkout_listed = linked.is_some();
                let checkout_birth = linked.and_then(SidebarWorktree::checkout_birth_time);
                let branch = if channel.checkout.is_some() {
                    linked.and_then(worktree_branch_name)
                } else {
                    primary_branch
                };
                let incarnation = crate::workspace_model::ChannelIncarnation {
                    registry,
                    channel: channel.id,
                    creation_ordinal: channel.ordinal,
                };
                let unchanged = project.channels.get(index).is_some_and(|row| {
                    row.id == channel.id
                        && row.title == title
                        && row.selected == selected
                        && row.activity == activity
                        && row.unread == unread
                        && row.attention == attention
                        && row.chats == chats
                        && row.without_a_tab == without_a_tab
                        && row.has_panes == has_panes
                        && row.members == members
                        && row.navigation_binding().is_some_and(|binding| {
                            binding.incarnation == incarnation
                                && binding.checkout == channel.checkout
                                && binding.checkout_listed == checkout_listed
                                && binding.checkout_birth == checkout_birth
                        })
                        && row.deletion == deletion
                        && row.notification_preview.as_ref() == notification_preview
                        && row.scheduled == scheduled
                        && row.unfinished == unfinished
                        && row.background == background
                        && row.last_active == last_active
                        && row.branch.as_deref() == branch
                });
                if !unchanged {
                    let mut row = SidebarChannel::new(
                        channel.id,
                        title.into_owned(),
                        selected,
                        activity,
                        unread,
                        chats,
                        has_panes,
                        channel.ordinal,
                    )
                    .with_members(members)
                    .with_chats_without_a_tab(without_a_tab)
                    .with_attention(attention)
                    .with_navigation_binding(
                        sidebar::navigation::ChannelBinding {
                            incarnation,
                            checkout: channel.checkout.clone(),
                            checkout_listed,
                            checkout_birth,
                        },
                    );
                    row.deletion = deletion;
                    row = row
                        .with_notification_preview(notification_preview.cloned())
                        .with_scheduled(scheduled)
                        .with_unfinished(unfinished)
                        .with_background(background)
                        .with_last_active(last_active)
                        .with_branch(branch.map(str::to_owned));
                    changed_rows.push((position, index, row));
                }
                index += 1;
            }
            if index != project.channels.len() {
                row_counts.push((position, index));
            }
        }
        self.work_ui.place_sessions(places);
        self.channel_ui.schedule_changes_at = schedule_changes_at;
        if !changed_rows.is_empty() || !row_counts.is_empty() {
            let projects = &mut *self.sidebar_model.projects;
            // Ascending per project, so a row past the end is always the next one.
            for (position, index, row) in changed_rows {
                let channels = &mut projects[position].channels;
                if index < channels.len() {
                    channels[index] = row;
                } else {
                    channels.push(row);
                }
            }
            for (position, count) in row_counts {
                projects[position].channels.truncate(count);
            }
        }
        let project_worktrees_revs = self
            .sidebar_model
            .projects
            .iter()
            .map(|project| {
                (
                    project.id,
                    sidebar::SharedRevisioned::revision(&project.worktrees),
                    project.channels.len(),
                )
            })
            .collect();
        self.channel_ui.sidebar_cache = SidebarChannelsCache {
            durable_source: Arc::downgrade(&self.durable),
            projects_revision: sidebar::SharedRevisioned::revision(&self.sidebar_model.projects),
            project_worktrees_revs,
            registry,
            allow_previews,
            among_bots,
            active_channel: self.durable.active_channel,
            strip_generation: self.workspace_view_generation,
            has_bots: !self.automation_ui.summaries().is_empty()
                || !self.sidebar_model.bots.is_empty(),
            has_unlisted_channels,
            card_channels,
            open_chats,
            conversation_channel_project,
            shared_session_cards,
            channel_schedule_changes_at,
            row_schedule_changes_at_by_row: BTreeMap::new(),
            rows_populated: false,
            project_chat_cards: None,
        };
        if refresh_rows {
            self.refresh_chat_rows_with(now, Some(&window_facts));
        }
        window_facts
    }
}

impl Cagents {
    /// What the rows outside the channels say of the scheduled chats they
    /// show, of what resting ones left running, of what stopped ones left
    /// unfinished and of those out of usage, as a channel's row says of its
    /// own: a worktree's or checkout's, a pane's, and a folded
    /// header's. Where a chat shows depends on the pane checkouts and
    /// attention owners the worktree pass derives after the channels', so
    /// both passes end here.
    pub(super) fn refresh_chat_rows(&mut self, now: u64) {
        self.refresh_chat_rows_with(now, None);
    }

    fn refresh_chat_rows_with(
        &mut self,
        now: u64,
        precomputed_window_facts: Option<&BTreeMap<CardId, crate::chat::unfinished::Fact>>,
    ) {
        let mut changes_at = None::<u64>;
        let mut row_schedules = BTreeMap::new();
        let mut row_schedule_changes_at_by_row = BTreeMap::new();
        let places = sidebar::ChatPlaces::new(&self.durable, &self.sidebar_model.projects);
        for (row, schedules) in self.sidebar_state.scheduled_rows(&places) {
            if let Some(at) = schedules
                .iter()
                .filter_map(|schedule| super::chat_ui::schedule_changes_at(schedule, now))
                .min()
            {
                row_schedule_changes_at_by_row.insert(row, at);
                changes_at = Some(changes_at.map_or(at, |known| known.min(at)));
            }
            if let Some(headline) = super::chat_ui::schedule_row_headline(schedules, now) {
                row_schedules.insert(row, Arc::from(headline));
            }
        }
        self.sidebar_state.set_row_schedules(row_schedules);
        self.channel_ui.row_schedule_changes_at = changes_at
            .into_iter()
            .chain(self.waiting_facts_change_at(now))
            .min();
        let owned_window_facts;
        let window_facts = match precomputed_window_facts {
            Some(facts) => facts,
            None => {
                owned_window_facts = self.window_facts();
                &owned_window_facts
            }
        };
        let unfinished = self
            .sidebar_state
            .chat_rows(&places, self.row_facts(window_facts))
            .into_iter()
            .filter_map(|(row, facts)| Some((row, sidebar::Unfinished::of(facts)?)))
            .collect();
        self.sidebar_state.set_row_unfinished(unfinished);
        let backgrounds = self
            .sidebar_state
            .background_rows(&places)
            .into_iter()
            .filter_map(|(row, agents)| {
                Some((row, Arc::from(sidebar::background_line(agents, now)?)))
            })
            .collect();
        self.sidebar_state.set_row_backgrounds(backgrounds);
        let last_active = if !self.has_last_active() {
            BTreeMap::new()
        } else {
            self.sidebar_state
                .chat_rows(
                    &places,
                    self.durable
                        .cards
                        .iter()
                        .filter(|card| card.existence.is_open())
                        .filter_map(|card| Some((card.id, self.last_active(card)?))),
                )
                .into_iter()
                .filter_map(|(row, times)| Some((row, latest_of(times)?)))
                .collect()
        };
        self.sidebar_state.set_row_last_active(last_active);
        if self.channel_ui.sidebar_cache.durable_source.strong_count() > 0
            && self.channel_ui.sidebar_cache.durable_source.as_ptr() == Arc::as_ptr(&self.durable)
        {
            let projects_match = self.channel_ui.sidebar_cache.project_worktrees_revs.len()
                == self.sidebar_model.projects.len()
                && self
                    .channel_ui
                    .sidebar_cache
                    .project_worktrees_revs
                    .iter()
                    .zip(self.sidebar_model.projects.iter())
                    .all(|(&(id, wt_rev, ch_len), project)| {
                        id == project.id
                            && sidebar::SharedRevisioned::revision(&project.worktrees) == wt_rev
                            && ch_len == project.channels.len()
                    });
            if projects_match {
                self.channel_ui.sidebar_cache.projects_revision =
                    sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
                self.channel_ui.sidebar_cache.row_schedule_changes_at_by_row =
                    row_schedule_changes_at_by_row;
                self.channel_ui.sidebar_cache.rows_populated = true;
                self.channel_ui.sidebar_cache.project_chat_cards = None;
            }
        }
    }

    /// Folds attention into the rows the sidebar draws: counts first, then
    /// the pane rows they give. Every projection goes through here, so
    /// no caller can leave the pane rows behind the counts.
    pub(super) fn refresh_attention_projection(&mut self) {
        self.sidebar_state
            .refresh_attention_projection(&self.durable, &self.sidebar_model.projects);
        self.refresh_attention_card_rows();
    }

    /// The sidebar's pane rows, titled as their panes are beside their
    /// place: one per open conversation outside every channel. Every title
    /// report comes through here, and most change no row: those compare the
    /// rows in place and stop, and the rest rebuild only the projects whose
    /// rows changed.
    pub(super) fn refresh_attention_card_rows(&mut self) {
        // A pane hidden while it closes has no row, as a closed one has none,
        // whichever workspace it is in.
        let stale = self.sidebar_model.stale_panes(&self.sidebar_state, |id| {
            self.card_state(id)
                .filter(|_| !self.closes_out_of_sight(id))
                .map(|card| self.pane_row_title(card))
        });
        if stale.is_empty() {
            return;
        }
        let mut titles = self
            .sidebar_state
            .pane_cards()
            .filter(|id| !self.closes_out_of_sight(*id))
            .filter_map(|id| {
                let card = self.card_state(id)?;
                Some((id, self.pane_row_title(card).to_owned()))
            })
            .collect::<HashMap<_, _>>();
        self.sidebar_model
            .set_panes(&self.sidebar_state, &stale, |id| titles.remove(&id));
    }
}

/// When the last of a row's chats was at work, once none is; see
/// [`Cagents::last_active`].
fn latest_of(chats: Vec<Option<u64>>) -> Option<u64> {
    chats
        .into_iter()
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .max()
}

const CHANNEL_DELETE_START_TIMEOUT: Duration = Duration::from_secs(45);

fn wait_for_channel_start(id: ChannelId, deadline: Instant) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50)),
        )
        .await;
        Message::ChannelUi(Action::RetryDelete(id, deadline))
    })
}

/// Where the app reopens a chat that isn't in a pane, as the commands that
/// get there are labeled.
pub(super) const REOPENING_CHATS: &str = "from Resume chat in the new tab (+) menu";

/// What deleting `channels` channels does to the `chats` and `terminals` in
/// them: what closes, what can be opened again and where, and what is gone.
pub(super) fn closing_note(channels: usize, chats: usize, terminals: usize) -> String {
    let some = |count: usize, noun: &str| match count {
        1 => format!("a {noun}"),
        count => format!("{count} {noun}s"),
    };
    let one_or_many =
        |count: usize, one: &'static str, many: &'static str| if count == 1 { one } else { many };
    let channel = one_or_many(channels, "The channel", "The channels");
    let its = one_or_many(channels, "its", "their");
    let terminal = one_or_many(terminals, "terminal", "terminals");
    let again = format!(
        "You can open the {} again {REOPENING_CHATS}.",
        one_or_many(chats, "chat", "chats")
    );
    match (chats, terminals) {
        (0, 0) => format!(
            "No chats or terminals are open in {}.",
            one_or_many(channels, "it", "them")
        ),
        (chats, 0) => format!(
            "This stops and closes {}. {again} {channel} can't be brought back.",
            some(chats, "chat")
        ),
        (0, terminals) => format!(
            "This stops and closes {}. {channel} and {its} {terminal} can't be brought back.",
            some(terminals, "terminal")
        ),
        (chats, terminals) => format!(
            "This stops and closes {} and {}. {again} {channel} and {its} {terminal} can't be brought back.",
            some(chats, "chat"),
            some(terminals, "terminal")
        ),
    }
}

/// What the delete confirmation says about unsaved editors, naming each.
/// `channels` counts what the confirmation deletes.
pub(super) fn unsaved_editors_notice<'a>(
    unsaved: impl IntoIterator<Item = &'a (CardId, String)>,
    channels: usize,
) -> Option<String> {
    let deleted = if channels == 1 {
        "the channel is deleted"
    } else {
        "the channels are deleted"
    };
    let names = unsaved
        .into_iter()
        .map(|(_, name)| format!("\"{name}\""))
        .collect::<Vec<_>>();
    let list = match names.as_slice() {
        [] => return None,
        [one] => {
            return Some(format!(
                "{one} has unsaved changes. You can save or discard them before {deleted}."
            ));
        }
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    };
    Some(format!(
        "{list} have unsaved changes. You can save or discard each before {deleted}."
    ))
}

/// A channel still waiting for its first accepted prompt has to be nameable
/// anyway: a row has to label it, and a dialog about to destroy it has to say
/// which one it means.
pub(super) fn channel_display_title<'a>(
    channel: &'a ProjectChannel,
    project: Option<&SidebarProject>,
) -> Cow<'a, str> {
    if !channel.title.is_empty() {
        return Cow::Borrowed(&channel.title);
    }
    default_channel_title(project)
}

pub(super) fn worktree_branch_name(worktree: &SidebarWorktree) -> Option<&str> {
    if worktree.detached {
        return None;
    }
    worktree
        .branch
        .as_deref()
        .map(|branch| branch.strip_prefix("refs/heads/").unwrap_or(branch))
        .filter(|branch| !branch.is_empty())
}

pub(super) fn primary_worktree(project: &SidebarProject) -> Option<&SidebarWorktree> {
    if project.kind != ProjectKind::Git {
        return None;
    }
    let folder = project.folder();
    project
        .worktrees
        .iter()
        .find(|worktree| worktree.path == folder)
}

pub(super) fn primary_branch_name(project: &SidebarProject) -> Option<&str> {
    primary_worktree(project).and_then(worktree_branch_name)
}

fn default_channel_title(project: Option<&SidebarProject>) -> Cow<'static, str> {
    match project.and_then(primary_branch_name) {
        Some(branch) => Cow::Owned(format!("New channel · {branch}")),
        None => Cow::Borrowed("New channel"),
    }
}

#[cfg(test)]
pub(in crate::app) mod tests;

#[cfg(test)]
mod revival_tests;

#[cfg(test)]
pub(in crate::app) mod close_tests;
