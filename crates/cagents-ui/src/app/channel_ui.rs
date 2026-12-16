use super::*;
use crate::model::{ChannelId, ProjectChannel};
use crate::sidebar::SidebarChannel;
use crate::workspace_model::ModelEdit;
use std::collections::BTreeMap;

mod checkout;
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
    let Some(mut client) = connect_for_chat_close(&socket, &source)? else {
        return Ok(());
    };
    close_captured_chat_with(&mut client, &source)
}

pub(super) fn connect_for_chat_close(
    socket: &std::path::Path,
    source: &crate::chat::Session,
) -> Result<Option<crate::control::ControlClient>, String> {
    let client = connect(socket)?;
    if client.is_none() {
        no_daemon_captured_close_result(source)?;
    }
    Ok(client)
}

fn no_daemon_captured_close_result(source: &crate::chat::Session) -> Result<(), String> {
    if source.terminal.is_some()
        || source.owned_codex_listener.is_some()
        || source.native_continuity.retains_provider()
    {
        return Err(
            "Reconnect the daemon to confirm the retained native provider has stopped".into(),
        );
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
    "An agent runs this conversation, so it can't start a new one in its place. Close it instead."
        .into()
}

fn captured_chat_changed() -> String {
    "The hosted chat does not match the exact saved conversation".into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenAgents {
    Keep,
    Retire,
    Spare,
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
        return no_daemon_close_result(&sessions);
    };
    close_sessions_through(client, &socket, &sessions, open_agents)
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
            let Some(live) = chats.iter().find(|live| live.id == session.id) else {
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
            let closed = client.close_chat(live.clone());
            if closed.is_ok() && open_agents == OpenAgents::Retire {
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
                        no_daemon_close_result(sessions)
                    };
                };
                client = fresh;
                if client
                    .list_chats()
                    .map_err(|error| error.to_string())?
                    .iter()
                    .any(|chat| chat.id == live.id)
                {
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
                return no_daemon_close_result(sessions);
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
    if open_agents == OpenAgents::Retire {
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
fn closes_unhosted(
    session: &crate::chat::Session,
    open_agents: OpenAgents,
    agents: &mut Option<Vec<crate::agent_execution::Agent>>,
    client: &mut crate::control::ControlClient,
) -> Result<bool, String> {
    let retained = may_have_retained_owner(session);
    Ok(match open_agents {
        OpenAgents::Keep => retained,
        OpenAgents::Spare => {
            retained && !bound_to_open_agent(session, read_open_agents(agents, client)?)
        }
        OpenAgents::Retire => {
            retained || bound_to_open_agent(session, read_open_agents(agents, client)?)
        }
    })
}

fn may_have_retained_owner(session: &crate::chat::Session) -> bool {
    session.owned_codex_listener.is_some()
        || matches!(
            session.native_continuity,
            crate::chat::NativeContinuity::Durable { .. }
        )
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

fn no_daemon_close_result(sessions: &[CardKind]) -> Result<(), String> {
    if sessions
        .iter()
        .any(|kind| matches!(kind, CardKind::Chat(session) if may_have_retained_owner(session)))
    {
        Err("Reconnect the daemon to confirm the retained native provider has stopped".into())
    } else {
        Ok(())
    }
}

/// A connection to the daemon, or `None` when no daemon is running. Retained
/// native owners can outlive it, so callers must not treat this as their exit.
fn connect(socket: &std::path::Path) -> Result<Option<crate::control::ControlClient>, String> {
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
        Err(error) => Err(format!(
            "Cannot reach the daemon to close sessions: {error}"
        )),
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
    /// [`Cagents::refresh_row_schedules`].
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
}

#[derive(Debug)]
struct ChannelCloseAttempt {
    operation: uuid::Uuid,
    registry: uuid::Uuid,
    project: ProjectId,
    members: Vec<CardId>,
    inactive: Vec<CardId>,
    panes: Vec<(CardId, CardKind, bool)>,
}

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
    if before == current {
        return true;
    }
    if !terminal_ended(current) {
        return false;
    }
    if let TerminalContinuity::RelaunchAvailable { recipe, .. } = &current.continuity
        && recipe != &before.launch
    {
        return false;
    }
    let mut ended = current.clone();
    ended.continuity = before.continuity.clone();
    &ended == before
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
// conversation, or moved pane.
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
        _ => false,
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
    unsaved: Vec<(CardId, String)>,
}

impl Consent {
    pub(super) fn conversations(&self) -> usize {
        self.conversations
    }

    /// The conversations and terminals deleting closes, as the confirmation
    /// names them: "its conversation and 2 terminals".
    fn closes(&self) -> Option<String> {
        let count = |wanted: fn(&PaneSource) -> bool| {
            self.panes
                .iter()
                .filter(|(_, source)| wanted(source))
                .count()
        };
        let chats = count(|source| matches!(source, PaneSource::Chat(_)));
        let terminals = count(|source| matches!(source, PaneSource::Terminal(_)));
        let phrase = |count: usize, noun: &str| match count {
            1 => noun.to_owned(),
            count => format!("{count} {noun}s"),
        };
        match (chats, terminals) {
            (0, 0) => None,
            (chats, 0) => Some(format!("its {}", phrase(chats, "conversation"))),
            (0, terminals) => Some(format!("its {}", phrase(terminals, "terminal"))),
            (chats, 1) => Some(format!(
                "its {} and a terminal",
                phrase(chats, "conversation")
            )),
            (chats, terminals) => Some(format!(
                "its {} and {}",
                phrase(chats, "conversation"),
                phrase(terminals, "terminal")
            )),
        }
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

    /// Whether any channel deletion is under way.
    pub(super) fn deletion_running(&self) -> bool {
        !self.deleting.is_empty()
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

    pub(super) fn focus_target() -> widget::Id {
        super::dialog_ui::Question::DeleteChannel.initial_focus(
            widget::Id::new("dialog.channel.close"),
            widget::Id::new("dialog.channel.confirm"),
        )
    }
}

impl Cagents {
    /// Utility panes and closed chats do not own the channel conversation name.
    pub(super) fn channel_primary_chat(&self, channel: &ProjectChannel) -> Option<CardId> {
        channel.cards.iter().copied().find(|id| {
            self.card_state(*id).is_some_and(|card| {
                card.existence.is_open() && matches!(card.kind, CardKind::Chat(_))
            })
        })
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

    pub(super) fn new_project_channel(&mut self) -> Task<Message> {
        let project = self
            .durable
            .active_channel
            .and_then(|id| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
            })
            .map(|channel| channel.project_id)
            .or_else(|| {
                self.active_workspace.as_deref().and_then(|path| {
                    self.sidebar_model
                        .worktree_at(path)
                        .map(|key| key.project_id)
                })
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
            });
        match project {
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
                .remove(&id)
                .is_some_and(|deletion| deletion.requested_here);
            // The registry can remove the channel while its sessions close:
            // removing its project removes all the project's channels there,
            // and this window retires each as a peer's deletion. The deletion
            // is then done, not refused as changed; only a failed close of its
            // sessions is still worth saying.
            if self.channel_ui.was_deleted(id)
                && !self.durable.channels.iter().any(|channel| channel.id == id)
            {
                if let Err(error) = result {
                    self.status = Some(
                        TransientNotice::error(
                            "The channel was removed, but closing its sessions failed",
                        )
                        .with_workspace_error(error)
                        .with_key(NoticeKey::ChannelDelete(id))
                        .answering_request_if(requested_here),
                    );
                }
                return Task::none();
            }
            let result = result
                .and_then(|()| {
                    self.channel_close_targets_current(id, &attempt).then_some(()).ok_or_else(|| {
                        "The channel's panes changed while sessions were closing; review them before deleting again".into()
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
                    self.channel_ui.deleted_cards.extend(
                        attempt
                            .panes
                            .iter()
                            .filter(|(_, kind, _)| !kind.is_utility())
                            .map(|(card, _, _)| *card),
                    );
                    self.finish_delete_channel(id)
                }
                Err(error) => {
                    let title = self
                        .durable
                        .channels
                        .iter()
                        .find(|channel| channel.id == id)
                        .map(|channel| {
                            channel_display_title(
                                channel,
                                self.sidebar_model.project(channel.project_id),
                            )
                        })
                        .unwrap_or(Cow::Borrowed("the channel"));
                    self.status = Some(
                        TransientNotice::error(format!("Could not delete {title}"))
                            .with_workspace_error(error.clone())
                            .with_key(NoticeKey::ChannelDelete(id))
                            .answering_request_if(requested_here),
                    );
                    self.channel_ui.failed.insert(id, error);
                    self.refresh_sidebar_channels();
                    Task::none()
                }
            };
        }
        if self.update_prepared
            || self.focused_repository_is_saving()
            || (self.modal_is_open() && !action.answers_own_dialog())
        {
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
                // Going to the channel already open goes back to the pane
                // last chosen there, not one the pointer crossed on its way
                // to the sidebar. Callers going to a pane of their own focus
                // it themselves, so only this plain open does this.
                let back = match self.remembered_focus() {
                    Some(card)
                        if self.durable.active_channel == Some(id)
                            && self.workspace.focused() != Some(card) =>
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
                Task::batch([back, scope])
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
                let focus = self.nested_modal_focus_target().unwrap_or_else(|| {
                    self.workspace
                        .focused()
                        .map(|card| self.card_keyboard_focus(card))
                        .unwrap_or_else(|| widget::Id::new(TOOLBAR_FOCUS_ID))
                });
                iced::widget::operation::focus(focus).map(cosmic::Action::App)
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
            self.status = Some(TransientNotice::warning("That project is being removed."));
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
            self.status = Some(TransientNotice::warning(format!(
                "Cannot open this worktree yet: {error}"
            )));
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
            Some(WorkspaceDestination::Worktree(_) | WorkspaceDestination::Folder(_)) => {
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

    /// Whether a card closed in channel `id` reopens from `scope`: from the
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
            let changed = "The channel changed while waiting for the shared workspace. Review it before deleting again.";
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
                        self.channel_ui.deleting.remove(&id);
                        self.channel_ui.failed.insert(id, changed.into());
                        self.status = Some(TransientNotice::warning(changed));
                        self.refresh_sidebar_channels();
                    }
                }
                DeferredChannelWrite::EditorsResolved(target) => {
                    if self.deferred_channel_deletion_current(id, &target) {
                        tasks.push(self.resume_channel_deletion(id));
                    } else {
                        self.cancel_channel_deletion(id);
                        self.status = Some(TransientNotice::warning(changed));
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
                    "The workspace changed. Reopen this pane again if it is still available.",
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
            self.status = Some(TransientNotice::warning(error).answering_request());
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
        let retired = self.retire_channel(revived, false);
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
        !parked && !self.channel_is_named(id) && self.channel_holds_nothing(id)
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

    /// Opens a channel's delete confirmation, or deletes an empty channel at
    /// once unless `always_confirm`.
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

    /// Shows the delete confirmation for `consent`, opening on Cancel.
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
        iced::widget::operation::focus(State::focus_target()).map(cosmic::Action::App)
    }

    /// Whether this editor holds work that closing it would lose: unsaved
    /// changes, a save still in flight, or a save whose outcome is unresolved.
    pub(super) fn editor_holds_unsaved_work(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime)) if runtime.blocks_navigation())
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
        .or_else(|| self.card_state(card).map(|state| state.title.clone()))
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

    /// Why `cards` cannot be deleted with their channel yet, if anything.
    fn channel_deletion_blocker(&self, cards: &[CardId]) -> Option<&'static str> {
        if cards.iter().any(|card| self.pane_transfer_pending(*card)) {
            Some("Wait for the pane move to finish before deleting this channel.")
        } else if cards
            .iter()
            .any(|&card| self.editor_holds_unsaved_work(card))
        {
            Some("Save or discard the unsaved editor changes in this channel before deleting it.")
        } else {
            None
        }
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
    /// channel that stays, and the channels with no session to close retire
    /// together, with one projection and one save.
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
                self.status = Some(TransientNotice::warning(blocker));
                continue;
            }
            self.channel_ui.deferred_project_deletions.remove(&id);
            let deadline = Instant::now() + CHANNEL_DELETE_START_TIMEOUT;
            self.channel_ui.deleting.insert(
                id,
                PendingDeletion {
                    deadline,
                    requested_here: requested_here || self.project_cleanup_requested_here(project),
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
        self.refresh_sidebar_channels();
        let leave = match successor {
            Some((project_id, successor)) => self.land_after_channel(project_id, successor),
            None => Task::none(),
        };
        let mut tasks = Vec::with_capacity(started.len() + 2);
        tasks.push(leave);
        let mut retired = Vec::new();
        let mut closing = Vec::new();
        for (id, cards, deadline) in started {
            self.cancel_pending_channel_chat_starts(&cards);
            if self.channel_has_starting_session(&cards) {
                tasks.push(wait_for_channel_start(id, deadline));
            } else if self.channel_holds_sessions(&cards) {
                closing.push(id);
            } else {
                self.channel_ui.deleting.remove(&id);
                retired.push(id);
            }
        }
        // The channels with nothing to close retire first, so each close
        // below captures its channel as their save left it.
        tasks.push(self.retire_channels(&retired, false));
        for id in closing {
            tasks.push(self.close_deleted_channel_sessions(id));
        }
        Task::batch(tasks)
    }

    /// Abandons pending or stuck chat starts and unadmitted view holds for a
    /// channel the user explicitly asked to delete, so deletion proceeds
    /// immediately instead of timing out into a wall of failed-deletion rows.
    /// Any in-flight daemon start is recorded in `chat_ui.abandoned` by
    /// `chat_discard` and torn down automatically if it later answers.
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
                self.chat_discard(card);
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
            .is_none_or(|deletion| deletion.deadline != deadline)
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
            self.cancel_pending_channel_chat_starts(&cards);
        }
        let starting = self.channel_has_starting_session(&cards);
        if let Some(reason) = blocker.or_else(|| {
            (starting && now >= deadline).then_some(
                "A session in this channel did not finish starting. Check its pane, then retry deletion.",
            )
        }) {
            self.channel_ui.deleting.remove(&id);
            self.channel_ui.failed.insert(id, reason.into());
            self.status =
                Some(TransientNotice::warning(reason).with_key(NoticeKey::ChannelDelete(id)));
            self.refresh_sidebar_channels();
            Task::none()
        } else if starting {
            wait_for_channel_start(id, deadline)
        } else if self.channel_holds_sessions(&cards) {
            self.close_deleted_channel_sessions(id)
        } else {
            self.channel_ui.deleting.remove(&id);
            self.finish_delete_channel(id)
        }
    }

    /// Asks the daemon to close the sessions of channel `id`, being deleted,
    /// and captures what the channel holds so its answer is applied only to
    /// the channel it closed.
    fn close_deleted_channel_sessions(&mut self, id: ChannelId) -> Task<Message> {
        let Some((cards, project)) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .map(|channel| (channel.cards.clone(), channel.project_id))
        else {
            self.channel_ui.deleting.remove(&id);
            return Task::none();
        };
        let sessions = self.channel_sessions_to_close(&cards);
        // Its sessions run on the channel's device, which alone closes them.
        let endpoint = crate::device::registry().resolve(self.channel_device(id));
        let operation = uuid::Uuid::new_v4();
        let panes = self
            .durable
            .cards
            .iter()
            .filter(|card| {
                cards.contains(&card.id)
                    && card.existence.is_open()
                    && !self.shared_views.quarantined.contains(&card.id)
            })
            .map(|card| {
                (
                    card.id,
                    card.kind.clone(),
                    self.workspace_model
                        .views
                        .iter()
                        .any(|view| view.panes.iter().any(|pane| pane.id == card.id)),
                )
            })
            .collect();
        let inactive = cards
            .iter()
            .copied()
            .filter(|card| {
                self.card_state(*card)
                    .is_none_or(|state| !state.existence.is_open())
            })
            .collect();
        self.channel_ui.closing.insert(
            id,
            ChannelCloseAttempt {
                operation,
                registry: self.workspace_model.identity,
                project,
                members: cards,
                inactive,
                panes,
            },
        );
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
            attempt.panes.iter().any(|(captured, before, was_shared)| {
                *captured == card
                    && !self.pane_transfer_pending(card)
                    && !self
                        .durable
                        .channels
                        .iter()
                        .any(|channel| channel.id != id && channel.cards.contains(&card))
                    && self.card_state(card).is_some_and(|current| {
                        let retired_locally = !*was_shared && !current.existence.is_open();
                        let retired_shared = *was_shared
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
                        (retired_shared || retired_locally)
                            && closed_channel_source_matches(before, &current.kind)
                    })
            })
        };
        let mut current = channel.cards.iter().peekable();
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
        attempt.panes.iter().all(|(card, before, was_shared)| {
            let mut owners = self.workspace_model.views.iter().flat_map(|view| {
                view.panes
                    .iter()
                    .filter(move |pane| pane.id == *card)
                    .map(move |pane| (&view.scope, pane))
            });
            let shared_current = match (owners.next(), owners.next()) {
                (None, None) => !was_shared || removed(*card),
                (Some((scope, pane)), None) => {
                    *scope == crate::workspace_model::views::Scope::Channel(id)
                        && closed_channel_source_matches(before, &pane.kind)
                }
                _ => false,
            };
            !self.pane_transfer_pending(*card)
                && !self
                    .durable
                    .channels
                    .iter()
                    .any(|channel| channel.id != id && channel.cards.contains(card))
                && shared_current
                && self
                    .card_state(*card)
                    .is_some_and(|current| closed_channel_source_matches(before, &current.kind))
        })
    }

    pub(super) fn finish_delete_channel(&mut self, id: ChannelId) -> Task<Message> {
        self.retire_channel(id, false)
    }

    pub(super) fn retire_peer_channel(&mut self, id: ChannelId) -> Task<Message> {
        self.retire_channel(id, true)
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
        if deferred.is_empty() || self.update_prepared || self.workspace.pending_close().is_some() {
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
    pub(super) fn retire_registry_removed_channel(&mut self, id: ChannelId) -> Task<Message> {
        if self.keeps_registry_removed_channel(id) {
            return Task::none();
        }
        let withdrawn = self.withdrawn_channel_automation_panes(id, &self.workspace_model);
        self.detach_withdrawn_channel_automation_panes(id, &withdrawn);
        self.retire_peer_channel(id)
    }

    fn retire_channel(&mut self, id: ChannelId, passive: bool) -> Task<Message> {
        self.retire_channels(&[id], passive)
    }

    /// Retires each of `ids` that is still here, then settles the window once
    /// for all of them: however many channels go together, the sidebar is
    /// projected, the workspace saved and its panes swept once.
    fn retire_channels(&mut self, ids: &[ChannelId], passive: bool) -> Task<Message> {
        let mut retired = false;
        let mut selections = Vec::new();
        let mut freed_utility = false;
        for &id in ids {
            let Some(landing) = self.retire_channel_cards(id, passive) else {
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
            self.channel_offsets.remove(&id);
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
    fn retire_channel_cards(&mut self, id: ChannelId, passive: bool) -> Option<ChannelLanding> {
        let index = self
            .durable
            .channels
            .iter()
            .position(|channel| channel.id == id)?;
        self.forget_view_seed(&crate::workspace_model::views::Scope::Channel(id));
        let was_active = self.durable.active_channel == Some(id);
        let project_id = self.durable.channels[index].project_id;
        // Read while the channel is still listed. Only the active channel has
        // somewhere to land, and only a peer's deletion keeps panes needing a
        // worktree, so a project's channels retiring together don't each
        // search all the others.
        let successor = was_active
            .then(|| self.channel_successor(index).1)
            .flatten();
        let fallback = passive
            .then(|| self.project_primary_worktree(project_id))
            .flatten();
        let focused = self.durable.channels[index].focused;
        let mut retained_scope = None;
        let channel = Arc::make_mut(&mut self.durable).channels.remove(index);
        self.channel_ui.deferred_project_deletions.remove(&id);
        // While reopening, authorized cleanup can project a channel the
        // registry already removed without echoing its deletion to the writer.
        if !self.workspace_write_held() {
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
        let mut kept = false;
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
            self.retire_lsp_card(card);
            self.sidebar_state.forget_card_attention(card);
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
                    kept |= self.keep_unsent_on_close(card);
                }
                self.chat_discard(card);
            }
            self.cards.remove(&card);
            self.lifecycle.remove(card);
            if let Some(state) = self.card_state_mut(card) {
                state.existence = super::project_ui::removed_existence("channel deleted by user");
            }
        }
        if kept {
            self.report_kept_chat_work();
        }
        if retained_scope.is_some() {
            self.status = Some(TransientNotice::warning(
                "A channel was deleted in another client. Your unsaved work and running conversations stay in its worktree.",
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
        let internal = self.internal_channels();
        let stays = |channel: &ProjectChannel| {
            channel.id != leaving.id
                && channel.project_id == leaving.project_id
                && !self.channel_ui.is_deleting(channel.id)
                && !internal.contains(&channel.id)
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
            return (leaving.project_id, Some(id));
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
        (
            leaving.project_id,
            below.or(above).map(|channel| channel.id),
        )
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
        self.land_after_channel(project_id, successor)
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
            design::title("Delete channel?").into(),
            super::notice_body(match dialog.consent.closes() {
                None => format!("Delete \"{}\" from this workspace?", dialog.title),
                Some(closes) => format!("Delete \"{}\" and close {closes}?", dialog.title),
            }),
        ];
        if let Some(kept) = &dialog.kept {
            rows.push(design::caption(kept.as_str()).into());
        }
        if let Some(unsaved) = unsaved_editors_notice(&dialog.consent.unsaved) {
            rows.push(
                widget::text::body(unsaved)
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill)
                    .into(),
            );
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
                .id(widget::Id::new("dialog.channel.close"))
                .on_press(Message::ChannelUi(Action::Dismiss)),
            crate::ui_controls::button::destructive("Delete channel")
                .instead("Retry delete", dialog.failure.is_some())
                .id(widget::Id::new("dialog.channel.confirm"))
                .on_press_maybe(
                    (!self.workspace_write_held())
                        .then_some(Message::ChannelUi(Action::ConfirmDelete)),
                ),
        );
        // A long failure or list of unsaved editors scrolls; the answers stay
        // in reach.
        Some(super::dialog_ui::confirmation_surface(
            super::dialog_ui::Question::DeleteChannel,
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
        Arc::make_mut(&mut self.durable).channels[index].title = title.clone();
        Arc::make_mut(&mut self.durable).channels[index].title_source = source;
        self.publish_model_edit(ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision,
            title,
            source,
        });
        self.refresh_sidebar_channels();
        self.persist();
        true
    }

    /// Refresh cached rows after state changes, never during rendering.
    pub(super) fn refresh_sidebar_channels(&mut self) {
        #[cfg(test)]
        super::terminal_output_tests::record_sidebar_refresh();
        self.sidebar_state
            .set_channel_selected(self.durable.active_channel.is_some());
        self.refresh_attention_projection();
        let registry = self.workspace_model.identity;
        let durable = &self.durable;
        let mut cards = HashMap::new();
        for card in durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && !card.kind.is_utility())
        {
            cards.entry(card.id).or_insert(card);
        }
        let previews = &self.notification_ui.previews;
        let allow_previews = self.settings.notifications.message_previews;
        // One pass groups channels by project, keeping the durable vector's
        // order, so the refresh stays linear in channels and cards. An
        // internal channel gets no row.
        let internal = self.internal_channels();
        let mut project_channels = HashMap::<_, Vec<_>>::new();
        for channel in durable
            .channels
            .iter()
            .filter(|channel| !internal.contains(&channel.id))
        {
            project_channels
                .entry(channel.project_id)
                .or_default()
                .push(channel);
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
        // The active channel's strip can run ahead of its saved card list: a
        // pane inserted mid-strip is appended there until the next save. Its
        // panes are read in strip order, so the leftmost agent leads at once.
        let active_order = self.active_channel_order();
        let channel_ui = &self.channel_ui;
        let state = &self.sidebar_state;
        // A row's loop mark says when a run comes next, so the rows are
        // projected again when what one says would change by itself.
        let now = crate::chat::now_ms().unwrap_or_default();
        let mut schedule_changes_at = None::<u64>;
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
            let unnamed = default_channel_title(Some(project));
            // A folder has no checkout to call its main one.
            let main_checkout_title = (project.kind == crate::model::ProjectKind::Git).then(|| {
                checkout::main_checkout_channel_title(project, &channel_ui.known_branches)
            });
            // Only the oldest such channel is the checkout's, as the host
            // decides; this loop meets channels oldest first.
            let mut main_checkout_found = false;
            // Only a channel with an explicit checkout needs the index.
            // Share it among the project's channels, so status refreshes
            // never walk all worktrees once per channel.
            let mut worktree_paths = None;
            let mut index = 0;
            // Built in the durable vector's own order, which is the registry's
            // ascending creation ranks. Display order is not decided here:
            // `sidebar::channels_in_display_order` owns it, one named ordering
            // helper per row kind beside the one the worktree rows use.
            for channel in project_channels
                .get(&project.id)
                .into_iter()
                .flatten()
                .copied()
            {
                let title = if channel.title.is_empty() {
                    Cow::Borrowed(unnamed.as_ref())
                } else {
                    Cow::Borrowed(channel.title.as_str())
                };
                let selected = durable.active_channel == Some(channel.id);
                let deletion = channel_ui.row_deletion(channel.id);
                let mut conversations = BTreeMap::<_, sidebar::AttentionSummary>::new();
                let mut chats = 0;
                let mut has_panes = false;
                let mut members = sidebar::ChannelMembers::default();
                let mut schedules = Vec::new();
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
                    if matches!(&card.kind, CardKind::Chat(_))
                        || matches!(&card.kind, CardKind::Terminal(session)
                            if crate::agent::Provider::recognize_launch(&session.launch).is_some())
                        || state.card_activity(*id).is_some()
                    {
                        chats += 1;
                    }
                    let attention = state.card_attention(*id);
                    // Only a chat's connection reports a schedule, so one
                    // left from a chat since handed to a terminal is stale.
                    if matches!(&card.kind, CardKind::Chat(_))
                        && let Some(schedule) = state.card_schedule(*id)
                    {
                        schedules.push(schedule);
                    }
                    // A live agent shows as its provider; an open shell with no
                    // agent as a terminal. A chat whose provider has not
                    // started, or has ended, has no one to show.
                    let member = match (state.card_activity(*id), &card.kind) {
                        // A native chat reports an unknown state once its
                        // provider has exited, and before it has started.
                        (Some(activity), CardKind::Chat(_))
                            if activity.state == crate::agent::ActivityState::Unknown =>
                        {
                            None
                        }
                        (Some(activity), _) => Some(sidebar::ChannelMember::Agent(
                            activity.provider,
                            sidebar::ChannelMemberState::of(activity.state, attention.limited != 0),
                        )),
                        // A shell that ended, or whose runtime failed, has
                        // nobody in it.
                        (None, CardKind::Terminal(session))
                            if !super::terminal_ended(session)
                                && !matches!(
                                    session.continuity,
                                    TerminalContinuity::Failed { .. }
                                ) =>
                        {
                            Some(
                                match crate::agent::Provider::recognize_launch(&session.launch) {
                                    // An agent launched in the terminal that has
                                    // yet to report what it is doing.
                                    Some(provider) => sidebar::ChannelMember::Agent(
                                        provider,
                                        sidebar::ChannelMemberState::Running,
                                    ),
                                    None => sidebar::ChannelMember::Terminal,
                                },
                            )
                        }
                        (None, _) => None,
                    };
                    // The row's mark is the leftmost agent pane, the one the
                    // user reads the channel by in its pane strip; the cards
                    // are in pane order. Who needs the user is still told
                    // at the row's end, and the badge still counts everyone.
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
                let scheduled =
                    super::chat_ui::schedule_row_headline(schedules.iter().copied(), now);
                if let Some(at) = schedules
                    .iter()
                    .filter_map(|schedule| super::chat_ui::schedule_changes_at(schedule, now))
                    .min()
                {
                    schedule_changes_at =
                        Some(schedule_changes_at.map_or(at, |known| known.min(at)));
                }
                let notification_preview = notification_preview
                    .filter(|_| unread)
                    .map(|preview| &preview.text);
                let linked = channel.checkout.as_deref().and_then(|checkout| {
                    let paths = worktree_paths.get_or_insert_with(|| {
                        project
                            .worktrees
                            .iter()
                            .enumerate()
                            .map(|(index, row)| (row.path.as_path(), (index, row)))
                            .collect::<HashMap<_, _>>()
                    });
                    std::iter::once(checkout)
                        .chain(
                            self.known_worktree_roots
                                .aliases(checkout)
                                .iter()
                                .map(PathBuf::as_path),
                        )
                        .filter_map(|candidate| paths.get(candidate))
                        .min_by_key(|(index, _)| *index)
                        .map(|(_, row)| *row)
                });
                let checkout_listed = linked.is_some();
                let main_checkout = !main_checkout_found
                    && channel.checkout.is_none()
                    && channel.title_source == crate::model::ChannelTitleSource::Manual
                    && main_checkout_title.as_deref() == Some(channel.title.as_str());
                main_checkout_found |= main_checkout;
                let checkout_birth = linked.and_then(SidebarWorktree::checkout_birth_time);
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
                        && row.has_panes == has_panes
                        && row.members == members
                        && row.main_checkout == main_checkout
                        && row.navigation_binding().is_some_and(|binding| {
                            binding.incarnation == incarnation
                                && binding.checkout == channel.checkout
                                && binding.checkout_listed == checkout_listed
                                && binding.checkout_birth == checkout_birth
                        })
                        && row.deletion == deletion
                        && row.notification_preview.as_ref() == notification_preview
                        && row.scheduled == scheduled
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
                    .with_main_checkout(main_checkout)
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
                        .with_scheduled(scheduled);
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
        self.refresh_row_schedules(now);
        if changed_rows.is_empty() && row_counts.is_empty() {
            return;
        }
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
}

impl Cagents {
    /// What the rows outside the channels say of the scheduled chats they
    /// show, as a channel's row says of its own: a worktree's or checkout's,
    /// a pane's, and a folded header's. Where a chat shows depends on the
    /// pane checkouts and attention owners the worktree pass derives after
    /// the channels', so both passes end here.
    pub(super) fn refresh_row_schedules(&mut self, now: u64) {
        let mut changes_at = None::<u64>;
        let mut row_schedules = BTreeMap::new();
        for (row, schedules) in self
            .sidebar_state
            .scheduled_rows(&self.durable, &self.sidebar_model.projects)
        {
            if let Some(at) = schedules
                .iter()
                .filter_map(|schedule| super::chat_ui::schedule_changes_at(schedule, now))
                .min()
            {
                changes_at = Some(changes_at.map_or(at, |known| known.min(at)));
            }
            if let Some(headline) = super::chat_ui::schedule_row_headline(schedules, now) {
                row_schedules.insert(row, Arc::from(headline));
            }
        }
        self.sidebar_state.set_row_schedules(row_schedules);
        self.channel_ui.row_schedule_changes_at = changes_at;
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

/// What the delete confirmation says about unsaved editors, naming each.
fn unsaved_editors_notice(unsaved: &[(CardId, String)]) -> Option<String> {
    let names = unsaved
        .iter()
        .map(|(_, name)| format!("\"{name}\""))
        .collect::<Vec<_>>();
    let list = match names.as_slice() {
        [] => return None,
        [one] => {
            return Some(format!(
                "{one} has unsaved changes. You can save or discard them before the channel is deleted."
            ));
        }
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    };
    Some(format!(
        "{list} have unsaved changes. You can save or discard each before the channel is deleted."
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

fn default_channel_title(project: Option<&SidebarProject>) -> Cow<'static, str> {
    let branch = project.and_then(|project| {
        project
            .worktrees
            .iter()
            .find(|worktree| project.is_primary_worktree(&worktree.path))
            .and_then(|worktree| worktree.branch.as_deref())
    });
    match branch {
        Some(branch) => Cow::Owned(format!(
            "New channel · {}",
            branch.strip_prefix("refs/heads/").unwrap_or(branch)
        )),
        None => Cow::Borrowed("New channel"),
    }
}

#[cfg(test)]
pub(in crate::app) mod tests {
    use super::*;
    use crate::sidebar::RowDeletion;

    fn captured_home() -> crate::workspace_model::ChannelIncarnation {
        crate::workspace_model::ChannelIncarnation {
            registry: uuid::Uuid::new_v4(),
            channel: ChannelId::new(),
            creation_ordinal: 4,
        }
    }

    fn model_with_empty_channel(
        home: crate::workspace_model::ChannelIncarnation,
    ) -> crate::workspace_model::WorkspaceModel {
        use crate::workspace_model::views::{Scope, View};
        crate::workspace_model::WorkspaceModel {
            identity: home.registry,
            channels: vec![crate::workspace_model::ModelChannel {
                id: home.channel,
                repository: "/project".into(),
                title: "Work".into(),
                title_source: Default::default(),
                ordinal: home.creation_ordinal,
                checkout: None,
                internal: false,
                agent_title: None,
            }],
            views: vec![View {
                scope: Scope::Channel(home.channel),
                revision: 7,
                panes: vec![],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn deferred_empty_retirement_never_rebinds_to_replacement_registry_or_channel_incarnation() {
        let original = captured_home();
        for current in [
            crate::workspace_model::ChannelIncarnation {
                registry: uuid::Uuid::new_v4(),
                ..original
            },
            crate::workspace_model::ChannelIncarnation {
                creation_ordinal: original.creation_ordinal + 1,
                ..original
            },
            original,
        ] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let (send, received) = test_model_channel();
            app.workspace_model_tx = send;
            app.workspace_model = model_with_empty_channel(current).into();
            app.channel_ui
                .retire_candidates
                .insert(original, Retirement::Closed);
            app.retire_settled_empty_channels();
            if current == original {
                assert_eq!(
                    received.try_recv().unwrap(),
                    ModelEdit::RetireEmptyChannel {
                        home: original,
                        expected_view_revision: 7,
                    }
                );
            } else {
                assert!(
                    received.try_recv().is_err(),
                    "a delayed old close must not act on a replacement home"
                );
            }
            assert!(app.channel_ui.retire_candidates.is_empty());
        }
    }

    #[test]
    fn close_intent_captures_only_a_confirmed_original_home() {
        let original = captured_home();
        for ordinal in [
            original.creation_ordinal,
            crate::workspace_model::PENDING_ORDINAL,
        ] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let card = app.durable.cards[0].id;
            app.workspace_model =
                model_with_empty_channel(crate::workspace_model::ChannelIncarnation {
                    creation_ordinal: ordinal,
                    ..original
                })
                .into();
            Arc::make_mut(&mut app.durable)
                .channels
                .push(crate::model::ProjectChannel {
                    id: original.channel,
                    project_id: ProjectId::new(),
                    title: "Work".into(),
                    title_source: Default::default(),
                    ordinal,
                    shared: true,
                    cards: vec![card],
                    focused: Some(card),
                    checkout: None,
                });
            drop(app.close_emptied_channels(&[card]));
            assert_eq!(
                app.channel_ui.retire_candidates.contains_key(&original),
                ordinal != crate::workspace_model::PENDING_ORDINAL
            );
        }
    }

    /// Why the last deletion failed can run long; it scrolls, and Cancel and
    /// Retry stay in reach at the scaled minimum window.
    #[test]
    fn deletion_answers_stay_in_reach_beside_a_long_failure() {
        use super::super::dialog_ui::tests::{assert_actions_stay_in_reach, long_message};
        let (mut app, channel, _survivor, _card) = channel_with_a_conversation();
        drop(app.handle_channel_ui(Action::Delete(channel)));
        app.channel_ui.dialog.as_mut().unwrap().failure = Some(long_message());
        assert_actions_stay_in_reach(
            || super::super::dialog_ui::overlay(app.channel_dialog_view().unwrap(), None, 1.0),
            &["dialog.channel.close", "dialog.channel.confirm"].map(widget::Id::new),
        );
    }

    #[test]
    fn deletion_opens_on_cancel_and_enter_or_escape_keeps_the_channel_and_cards() {
        for enter in [false, true] {
            let (mut app, channel, _survivor, card) = channel_with_a_conversation();
            let original = app.card_state(card).unwrap().clone();
            let opening = app.handle_channel_ui(Action::Delete(channel));
            assert_eq!(
                super::super::tests::focused_element(app.channel_dialog_view().unwrap(), opening),
                Some(widget::Id::new("dialog.channel.close"))
            );
            let cancel = if enter {
                let message = super::super::dialog_ui::tests::enter_control(
                    app.channel_dialog_view().unwrap(),
                    State::focus_target(),
                );
                assert!(matches!(message, Message::ChannelUi(Action::Dismiss)));
                message
            } else {
                Message::KeyEvent {
                    event: keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::Escape),
                        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
                        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    },
                    captured: false,
                }
            };
            drop(app.update(cancel));
            assert!(!app.channel_ui.modal_open());
            assert!(
                app.durable
                    .channels
                    .iter()
                    .any(|current| current.id == channel)
            );
            assert_eq!(app.card_state(card), Some(&original));
            assert!(!app.channel_ui.deletion_running());
        }
    }

    #[test]
    fn primary_channel_guard_and_selection_share_git_directory_fallback() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            "/repo/.git".into(),
            vec![],
            vec![],
        ));
        let channel = ProjectChannel {
            id: ChannelId::new(),
            project_id: project,
            title: String::new(),
            title_source: Default::default(),
            ordinal: 0,
            shared: false,
            cards: vec![],
            focused: None,
            checkout: None,
        };
        Arc::make_mut(&mut app.durable)
            .channels
            .push(channel.clone());
        let protected = app.project_primary_worktree(project).unwrap();
        drop(app.select_channel(channel.id));
        assert_eq!(protected, Path::new("/repo"));
        assert_eq!(app.active_workspace.as_deref(), Some(protected.as_path()));
    }

    #[test]
    fn missing_daemon_is_not_close_proof_for_a_retained_native_card() {
        let mut session = chat_session();
        assert!(no_daemon_close_result(&[CardKind::Chat(session.clone())]).is_ok());
        session.launch.provider = crate::agent::Provider::Codex;
        session.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        assert!(no_daemon_close_result(&[CardKind::Chat(session)]).is_err());
        let mut unnamed = chat_session();
        unnamed.launch.provider = crate::agent::Provider::Codex;
        unnamed.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
            socket: "/owned/control.sock".into(),
            allocator: crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("owner"),
                host_incarnation: crate::model::HostIncarnation::new("incarnation"),
                boot_id: "boot".into(),
            },
        });
        assert!(no_daemon_close_result(&[CardKind::Chat(unnamed)]).is_err());
    }

    #[test]
    fn deleting_a_channel_closes_paired_sources_once_and_skips_exited_terminals() {
        use crate::model::{TerminalContinuity, TerminalExit};
        let app = super::super::tests::context_inspector_test_app(true);
        let CardKind::Terminal(source) = &app.durable.cards[0].kind else {
            panic!("fixture must have a terminal");
        };
        let mut chat = chat_session();
        chat.launch.provider = crate::agent::Provider::Codex;
        chat.terminal = Some(Box::new(source.clone()));
        let cards = vec![
            CardKind::Chat(chat.clone()),
            CardKind::Terminal(source.clone()),
        ];
        let ids = channel_terminal_ids(&cards, &[chat.clone()]);
        assert_eq!(ids, HashSet::from([source.id]));
        assert!(channel_terminal_needs_close(source, &ids));
        // The retained pairing is still needed after the chat actor disappears.
        assert_eq!(channel_terminal_ids(&cards[..1], &[]), ids);
        // The current descriptor, not a stale saved pairing, owns the source.
        let mut live = chat;
        let paired = live.terminal.as_mut().unwrap();
        paired.id = crate::model::TerminalId::new();
        let current = paired.id;
        assert_eq!(
            channel_terminal_ids(&cards[..1], &[live]),
            HashSet::from([current])
        );
        let exit = TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 0,
        };
        let mut ended = source.clone();
        ended.continuity = TerminalContinuity::Exited {
            last_exit: exit.clone(),
        };
        assert!(!channel_terminal_needs_close(&ended, &ids));
        ended.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: ended.launch.clone(),
            last_exit: Some(exit),
        };
        assert!(!channel_terminal_needs_close(&ended, &ids));
        assert!(!channel_terminal_needs_close(source, &HashSet::new()));
    }

    /// A channel is created to be used now, so the newest belongs at the top of
    /// its project rather than at the bottom of a list that only grows.
    #[test]
    fn a_newly_created_channel_renders_above_the_ones_before_it() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            vec![crate::sidebar::SidebarWorktree::from_durable(
                crate::model::WorktreeId::new(),
                "/repo".into(),
                Some("main".into()),
            )],
            Vec::new(),
        ));

        let _ = app.handle_channel_ui(Action::Create(project));
        let first = app.durable.active_channel.expect("the first channel opens");
        let _ = app.handle_channel_ui(Action::Create(project));
        let second = app
            .durable
            .active_channel
            .expect("the second channel opens");
        assert_ne!(first, second);

        app.refresh_sidebar_channels();
        let rows = crate::sidebar::channels_in_display_order(
            app.sidebar_model.projects[0].channels.iter(),
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, second, "the newest channel is the top row");
        assert_eq!(rows[1].id, first);
        let _ = app.handle_channel_ui(Action::Create(project));
        let third = app.durable.active_channel.unwrap();
        assert_ne!(third, second);
        assert_eq!(app.durable.channels.len(), 3);
        assert!(
            app.durable
                .channels
                .iter()
                .all(|channel| { channel.cards.len() == usize::from(channel.id == third) }),
            "only the active channel retains its unused default pane"
        );
        assert!(
            !app.modal_is_open(),
            "creating a channel opens its composer directly"
        );
    }

    #[test]
    fn a_projection_that_changes_no_channel_row_keeps_the_sidebar_revision() {
        use crate::sidebar::SharedRevisioned;

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let project = ProjectId::new();
        let id = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id,
                project_id: project,
                title: "Parser".into(),
                ordinal: 0,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));
        drop(app.project_workspace(false));
        let settled = SharedRevisioned::revision(&app.sidebar_model.projects);

        drop(app.project_workspace(false));
        app.refresh_sidebar_channels();
        assert_eq!(
            SharedRevisioned::revision(&app.sidebar_model.projects),
            settled,
            "rows that are already current take no new revision"
        );

        Arc::make_mut(&mut app.durable).channels[0].title = "Lexer".into();
        drop(app.project_workspace(false));
        assert_ne!(
            SharedRevisioned::revision(&app.sidebar_model.projects),
            settled,
            "a changed row takes a new revision"
        );
        assert_eq!(app.sidebar_model.projects[0].channels[0].title, "Lexer");

        Arc::make_mut(&mut app.durable).channels.clear();
        let renamed = SharedRevisioned::revision(&app.sidebar_model.projects);
        drop(app.project_workspace(false));
        assert_ne!(
            SharedRevisioned::revision(&app.sidebar_model.projects),
            renamed,
            "a removed row takes a new revision"
        );
        assert!(app.sidebar_model.projects[0].channels.is_empty());
    }

    #[test]
    fn channel_uses_first_prompt_and_preserves_saved_names() {
        use crate::workspace_model::views::{Pane, Scope, View};

        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = super::super::chat_ui::tests::live_chat_for_provider(
            &mut app,
            crate::agent::Provider::Omp,
            Some("first-provider-thread"),
        );
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
            panic!("the chat that learns the first prompt");
        };
        let target = runtime.target;
        let project = ProjectId::new();
        let id = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards[0].title = "Native chat".into();
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: project,
            title: String::new(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));

        app.refresh_sidebar_channels();
        assert_eq!(
            app.sidebar_model.projects[0].channels[0].title,
            "New channel"
        );
        Arc::make_mut(&mut app.durable).cards[0].title = "Explain the parser".into();
        app.refresh_sidebar_channels();
        assert_eq!(
            app.sidebar_model.projects[0].channels[0].title,
            "New channel"
        );

        // The live chat can learn its first thread before the shared pane
        // publishes the same ID. Its attached actor still owns the title.
        let mut pane =
            Pane::from_card(app.card_state(card).unwrap(), Some("/repo".into())).unwrap();
        let CardKind::Chat(canonical) = &mut pane.kind else {
            panic!("the registry holds the chat");
        };
        assert!(canonical.proof.is_some());
        canonical.launch.session_id = None;
        app.workspace_model.views.push(View {
            scope: Scope::Channel(id),
            revision: 1,
            panes: vec![pane],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });
        let prompt = format!("Explain the parser {}", "with detailed context ".repeat(12));
        let expected =
            crate::workspace_model::channel_title_from_prompt(&prompt).expect("prompt has a title");
        app.name_channel_from_prompt(target, &prompt, false);
        assert_eq!(app.durable.channels[0].title, expected);
        assert_eq!(app.sidebar_model.projects[0].channels[0].title, expected);

        let durable = Arc::make_mut(&mut app.durable);
        durable.cards[0].title = "A later conversation title".into();
        app.name_channel_from_prompt(target, "A later prompt must not replace it", false);
        app.refresh_sidebar_channels();
        assert_eq!(app.sidebar_model.projects[0].channels[0].title, expected);
        assert_eq!(app.durable.channels[0].title, expected);
    }

    #[test]
    fn channel_title_consumer_requires_primary_chat_and_current_view_despite_local_order() {
        use crate::model::ChannelTitleSource;
        use crate::workspace_model::views::{Pane, Scope, View};
        let mut app = super::super::tests::context_inspector_test_app(true);
        let utility = app.durable.cards[0].id;
        let mut a = app.durable.cards[0].clone();
        a.id = CardId::new();
        a.kind = CardKind::Chat(chat_session());
        let mut b = a.clone();
        b.id = CardId::new();
        b.kind = CardKind::Chat(chat_session());
        let id = ChannelId::new();
        let project = ProjectId::new();
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.extend([a.clone(), b.clone()]);
        durable.channels.push(ProjectChannel {
            id,
            project_id: project,
            title: String::new(),
            title_source: ChannelTitleSource::Prompt,
            ordinal: 0,
            shared: true,
            cards: vec![utility, a.id, b.id],
            focused: Some(a.id),
            checkout: None,
        });
        app.workspace_model.views.push(View {
            scope: Scope::Channel(id),
            revision: 1,
            panes: vec![
                Pane::from_card(&a, Some("/repo".into())).unwrap(),
                Pane::from_card(&b, Some("/repo".into())).unwrap(),
            ],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });
        assert_eq!(
            app.channel_primary_chat(&app.durable.channels[0]),
            Some(a.id)
        );
        assert!(!app.suggest_channel_title(
            b.id,
            "Sibling conversation".into(),
            ChannelTitleSource::Provider
        ));
        assert!(app.suggest_channel_title(
            a.id,
            "Encryption review".into(),
            ChannelTitleSource::Provider
        ));
        assert!(app.suggest_channel_title(
            a.id,
            "Encryption and throughput review".into(),
            ChannelTitleSource::Provider
        ));
        assert!(!app.suggest_channel_title(
            a.id,
            "Encryption and throughput review".into(),
            ChannelTitleSource::Provider
        ));
        // A watcher can update the authoritative view before the local cards
        // are projected. Local stale primary membership alone grants nothing.
        app.workspace_model.views[0].panes.swap(0, 1);
        app.workspace_model.views[0].revision += 1;
        assert!(!app.suggest_channel_title(
            a.id,
            "Delayed old owner".into(),
            ChannelTitleSource::Provider
        ));
        let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
        channel.cards = vec![utility, b.id, a.id];
        channel.title.clear();
        channel.title_source = ChannelTitleSource::Prompt;
        assert!(app.suggest_channel_title(
            b.id,
            "Review the next task".into(),
            ChannelTitleSource::Prompt
        ));
        let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
        channel.title = "My project name".into();
        channel.title_source = ChannelTitleSource::Manual;
        assert!(!app.suggest_channel_title(
            b.id,
            "Late generated name".into(),
            ChannelTitleSource::Provider
        ));
        assert_eq!(app.durable.channels[0].title, "My project name");
    }

    /// Channel rows are rebuilt on every structural update, so the refresh
    /// must stay linear: many projects, channels and cards produce exactly the
    /// rows a per-project scan would, in durable order.
    #[test]
    fn sidebar_channel_rows_at_scale_follow_durable_order_per_project() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let template = app.durable.cards[0].clone();
        let projects = (0..8).map(|_| ProjectId::new()).collect::<Vec<_>>();
        for (index, project) in projects.iter().enumerate() {
            app.sidebar_model.projects.push(SidebarProject::new(
                *project,
                RepositoryId::new(),
                format!("project {index}"),
                format!("/repo-{index}").into(),
                Vec::new(),
                Vec::new(),
            ));
        }
        let durable = Arc::make_mut(&mut app.durable);
        // Interleave projects so grouping cannot rely on adjacency.
        for ordinal in 0..200 {
            let cards = (0..3)
                .map(|_| {
                    let mut card = template.clone();
                    card.id = CardId::new();
                    durable.cards.push(card.clone());
                    card.id
                })
                .collect::<Vec<_>>();
            durable.channels.push(ProjectChannel {
                title_source: Default::default(),
                id: ChannelId::new(),
                project_id: projects[ordinal % projects.len()],
                title: format!("channel {ordinal}"),
                ordinal: ordinal as u32,
                shared: false,
                focused: cards.first().copied(),
                cards,
                checkout: None,
            });
        }
        let live = app.durable.channels[7].id;
        app.channel_ui.failed.insert(live, "kept".into());
        app.channel_ui
            .failed
            .insert(ChannelId::new(), "gone".into());

        app.refresh_sidebar_channels();
        for project in &app.sidebar_model.projects {
            let expected = app
                .durable
                .channels
                .iter()
                .filter(|channel| channel.project_id == project.id)
                .map(|channel| (channel.id, channel.title.as_str()))
                .collect::<Vec<_>>();
            let rows = project
                .channels
                .iter()
                .map(|row| (row.id, row.title.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(rows, expected);
            assert!(project.channels.iter().all(|row| row.has_panes));
        }
        assert_eq!(
            app.channel_ui.failed.keys().copied().collect::<Vec<_>>(),
            [live],
            "only live channels keep a failure"
        );

        // A removed channel leaves its project's rows on the next refresh.
        let removed = Arc::make_mut(&mut app.durable).channels.remove(0);
        app.refresh_sidebar_channels();
        let rows = &app.sidebar_model.projects[0].channels;
        assert!(rows.iter().all(|row| row.id != removed.id));
        assert_eq!(rows.len(), 200 / projects.len() - 1);
    }

    /// The chrome pass resolves channel titles in one sweep; it must present a
    /// chat exactly as the single-card lookup does.
    #[test]
    fn chat_chrome_takes_its_channel_title_like_the_single_card_lookup() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let other = ChannelId::new();
        let named = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let session = chat_session();
        durable.cards[0].title = session.launch.provider.chat_title().into();
        durable.cards[0].kind = crate::model::CardKind::Chat(session);
        let project = ProjectId::new();
        // An untitled channel first: the first *titled* channel names the chat.
        for (id, title) in [(other, ""), (named, "Parser rewrite")] {
            durable.channels.push(ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id,
                project_id: project,
                title: title.into(),
                ordinal: 0,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        }
        drop(app.sync_chrome());
        let state = app.card_state(card).unwrap();
        assert_eq!(app.card_display_title(state), "Parser rewrite");
        assert_eq!(app.repository_chrome(state), "Parser rewrite");
        assert_eq!(app.card_chrome[&card].title, "Parser rewrite");

        Arc::make_mut(&mut app.durable).channels[1].title = "Renamed".into();
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&card].title, "Renamed");
    }

    fn chat_session() -> crate::chat::Session {
        crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe: crate::model::LaunchRecipe {
                    unset_environment: Default::default(),
                    program: "/bin/sh".into(),
                    arguments: Vec::new(),
                    working_directory: std::path::PathBuf::from("/tmp"),
                    environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
        }
    }

    /// A channel contains chats rather than being one, so its row reports how
    /// many it holds. Only open chat cards count: a terminal that happens to
    /// live in the channel is not a conversation, and a closing card is no
    /// longer there. The channel's own identity is unaffected by either, which
    /// is what keeps a channel-level action distinct from the chats inside it.
    #[test]
    fn a_channel_row_counts_only_the_open_chats_it_contains() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let id = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let terminal = durable.cards[0].id;
        let first = CardId::new();
        let second = CardId::new();
        let mut chat = durable.cards[0].clone();
        chat.kind = crate::model::CardKind::Chat(chat_session());
        chat.id = first;
        chat.title = "Explain the parser".into();
        durable.cards.push(chat.clone());
        chat.id = second;
        chat.kind = crate::model::CardKind::Chat(chat_session());
        chat.title = "Draft the migration".into();
        durable.cards.push(chat);
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: project,
            title: "Investigation".into(),
            ordinal: 0,
            shared: false,
            cards: vec![terminal, first, second],
            focused: Some(first),
            checkout: None,
        });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));

        app.refresh_sidebar_channels();
        assert_eq!(app.sidebar_model.projects[0].channels[0].chats, 2);
        assert_eq!(app.sidebar_model.projects[0].channels[0].id, id);

        let durable = Arc::make_mut(&mut app.durable);
        durable
            .cards
            .iter_mut()
            .find(|card| card.id == second)
            .unwrap()
            .existence = Existence::Closing {
            operation_id: crate::model::OperationId::new(),
        };
        app.refresh_sidebar_channels();
        assert_eq!(app.sidebar_model.projects[0].channels[0].chats, 1);
        assert_eq!(app.sidebar_model.projects[0].channels[0].id, id);
    }

    /// Any open card makes a channel somewhere the user has work, a plain
    /// shell included, even though only conversations count as its chats.
    /// Once the last one closes the row has nothing open and mutes.
    #[test]
    fn a_channel_row_holds_panes_while_any_card_in_it_is_open() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let shell = app.durable.cards[0].id;
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id: ChannelId::new(),
                project_id: project,
                title: "Investigation".into(),
                ordinal: 0,
                shared: false,
                cards: vec![shell],
                focused: Some(shell),
                checkout: None,
            });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));

        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert_eq!(row.chats, 0, "a shell is not a conversation");
        assert!(row.has_panes, "but it is an open pane");

        Arc::make_mut(&mut app.durable).cards[0].existence =
            super::super::project_ui::removed_existence("closed");
        app.refresh_sidebar_channels();
        assert!(!app.sidebar_model.projects[0].channels[0].has_panes);
    }

    /// The Work board names an untitled agent by the channel it is open in,
    /// as the sidebar names that channel, and follows a rename and a close.
    #[test]
    fn the_work_board_learns_which_channel_each_session_is_open_in() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let shell = app.durable.cards[0].id;
        let session = super::super::notification_ui::card_session(&app.durable.cards[0]).unwrap();
        let channel = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id: channel,
                project_id: project,
                title: "Investigation".into(),
                ordinal: 0,
                shared: false,
                cards: vec![shell],
                focused: Some(shell),
                checkout: None,
            });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));
        let place = |app: &super::super::Cagents| {
            app.work_ui
                .place_of(session)
                .map(|place| (place.channel.clone(), place.position))
        };

        app.refresh_sidebar_channels();
        assert_eq!(place(&app), Some(("Investigation".into(), 0)));
        Arc::make_mut(&mut app.durable).channels[0].title = "Login fix".into();
        app.refresh_sidebar_channels();
        assert_eq!(place(&app), Some(("Login fix".into(), 0)));
        Arc::make_mut(&mut app.durable).cards[0].existence =
            super::super::project_ui::removed_existence("closed");
        app.refresh_sidebar_channels();
        assert_eq!(place(&app), None);
    }

    /// The row counts who is at work in the channel: each live agent by its
    /// provider, the leftmost agent's kind first and the rest working first,
    /// then each open shell. A chat
    /// whose provider has not started shows nothing, and an ended shell drops
    /// out, as does an agent whose activity ends.
    #[test]
    fn a_channel_row_shows_its_live_agents_then_its_shells() {
        use crate::agent::{Activity, ActivityState, Provider};
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let shell = durable.cards[0].id;
        let [idle, working, unstarted] = [CardId::new(), CardId::new(), CardId::new()];
        for id in [idle, working, unstarted] {
            let mut chat = durable.cards[0].clone();
            chat.kind = crate::model::CardKind::Chat(chat_session());
            chat.id = id;
            durable.cards.push(chat);
        }
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: project,
            title: "Investigation".into(),
            ordinal: 0,
            shared: false,
            cards: vec![shell, idle, working, unstarted],
            focused: Some(idle),
            checkout: None,
        });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));
        app.sidebar_state
            .set_card_activity(idle, Activity::new(Provider::Codex, ActivityState::Idle));
        app.sidebar_state.set_card_activity(
            working,
            Activity::new(Provider::Claude, ActivityState::Working),
        );
        // What a native chat reports before its provider starts and after it
        // exits.
        app.sidebar_state.set_card_activity(
            unstarted,
            Activity::new(Provider::Claude, ActivityState::Unknown),
        );

        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert_eq!(
            row.members.description(),
            "Codex, idle; Claude Code, working; Terminal"
        );
        assert!(
            row.tooltip_for_test()
                .contains("Codex, idle; Claude Code, working; Terminal")
        );
        assert!(
            row.accessible_name_for_test()
                .contains("Codex, idle; Claude Code, working; Terminal")
        );
        // The members say who is working; the attention line doesn't again.
        assert_eq!(row.attention.working, 1);
        assert!(
            !row.tooltip_for_test().contains("1 agent working"),
            "{}",
            row.tooltip_for_test()
        );
        assert!(!row.accessible_name_for_test().contains("1 agent working"));

        let durable = Arc::make_mut(&mut app.durable);
        let crate::model::CardKind::Terminal(session) = &mut durable.cards[0].kind else {
            panic!("the fixture's first card is a shell");
        };
        // A shell whose runtime failed has nobody in it.
        session.continuity = crate::model::TerminalContinuity::Failed {
            typed_error: crate::model::RuntimeError {
                code: "spawn".into(),
                message: "fixture".into(),
            },
            retryable: true,
        };
        app.refresh_sidebar_channels();
        assert_eq!(
            app.sidebar_model.projects[0].channels[0]
                .members
                .description(),
            "Codex, idle; Claude Code, working"
        );

        let durable = Arc::make_mut(&mut app.durable);
        let crate::model::CardKind::Terminal(session) = &mut durable.cards[0].kind else {
            panic!("the fixture's first card is a shell");
        };
        session.continuity = crate::model::TerminalContinuity::Exited {
            last_exit: super::super::terminal_exit(0, None),
        };
        app.sidebar_state.clear_agent_activity(working);
        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert_eq!(row.members.description(), "Codex, idle");

        app.sidebar_state.clear_agent_activity(idle);
        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert!(row.members.is_empty(), "the channel keeps its glyph");
    }

    /// The row's mark is the leftmost agent pane, whatever the others are
    /// doing: it is the pane the user reads the channel by in its strip. A
    /// plain shell before it does not lead, and moving another agent's pane
    /// to the left hands it the mark. The badge still counts everyone and
    /// the row's end still says who is working.
    #[test]
    fn a_channel_row_is_led_by_its_leftmost_agent_pane() {
        use crate::agent::{Activity, ActivityState, Provider};
        use crate::sidebar::{ChannelMember, ChannelMemberState};
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let shell = durable.cards[0].id;
        let [terminal_agent, chat] = [CardId::new(), CardId::new()];
        let mut agent_terminal = durable.cards[0].clone();
        agent_terminal.id = terminal_agent;
        durable.cards.push(agent_terminal);
        let mut claude = durable.cards[0].clone();
        claude.kind = crate::model::CardKind::Chat(chat_session());
        claude.id = chat;
        durable.cards.push(claude);
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: project,
            title: "halfcheetah".into(),
            ordinal: 0,
            shared: false,
            cards: vec![shell, terminal_agent, chat],
            focused: Some(chat),
            checkout: None,
        });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));
        app.sidebar_state.set_card_activity(
            terminal_agent,
            Activity::new(Provider::Antigravity, ActivityState::Idle),
        );
        app.sidebar_state.set_card_activity(
            chat,
            Activity::new(Provider::Claude, ActivityState::Working),
        );

        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert_eq!(
            row.members.lead(),
            Some(ChannelMember::Agent(
                Provider::Antigravity,
                ChannelMemberState::Idle
            )),
            "the leftmost agent leads though another works and a shell is further left"
        );
        assert_eq!(row.members.len(), 3, "the badge counts every member");
        assert_eq!(row.attention.working, 1, "the row's end says who works");

        // Dragging the chat's tab to the front hands it the mark.
        Arc::make_mut(&mut app.durable).channels[0].cards = vec![chat, shell, terminal_agent];
        app.refresh_sidebar_channels();
        assert_eq!(
            app.sidebar_model.projects[0].channels[0].members.lead(),
            Some(ChannelMember::Agent(
                Provider::Claude,
                ChannelMemberState::Working
            ))
        );

        // With no agent left, the shell is all there is to show.
        app.sidebar_state.clear_agent_activity(chat);
        app.sidebar_state.clear_agent_activity(terminal_agent);
        Arc::make_mut(&mut app.durable).channels[0].cards = vec![chat, shell];
        app.refresh_sidebar_channels();
        assert_eq!(
            app.sidebar_model.projects[0].channels[0].members.lead(),
            Some(ChannelMember::Terminal)
        );

        // The channel on screen is read in its strip's order, which runs
        // ahead of its saved cards: a pane put at the front of the strip
        // leads before the next save moves it there in the saved list.
        for (card, provider, state) in [
            (terminal_agent, Provider::Antigravity, ActivityState::Idle),
            (chat, Provider::Claude, ActivityState::Working),
        ] {
            app.sidebar_state
                .set_card_activity(card, Activity::new(provider, state));
        }
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels[0].cards = vec![shell, terminal_agent, chat];
        durable.active_channel = Some(durable.channels[0].id);
        app.workspace
            .add_card(
                WorkspaceCard::new(chat, "halfcheetah", CardWidth::Fraction(0.5)).unwrap(),
                0,
                false,
            )
            .unwrap();
        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert_eq!(
            row.members.lead(),
            Some(ChannelMember::Agent(
                Provider::Claude,
                ChannelMemberState::Working
            ))
        );
        assert!(
            row.members
                .description()
                .starts_with("Claude Code, working"),
            "the tooltip opens with the member the mark shows: {}",
            row.members.description()
        );
    }

    /// The tooltip lists the members its badge counts, followed by the
    /// remaining chats (#3593). An idle agent and a shell both count as
    /// members. A channel with no members shows its chat count.
    #[test]
    fn a_channel_rows_tooltip_names_whom_its_badge_counts() {
        use crate::agent::{Activity, ActivityState, Provider};
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let shell = durable.cards[0].id;
        let [claude, codex, ended] = [CardId::new(), CardId::new(), CardId::new()];
        for id in [claude, codex, ended] {
            let mut chat = durable.cards[0].clone();
            chat.kind = crate::model::CardKind::Chat(chat_session());
            chat.id = id;
            durable.cards.push(chat);
        }
        let channel = |cards: Vec<CardId>| ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: project,
            title: "Investigation".into(),
            ordinal: 0,
            shared: false,
            focused: cards.first().copied(),
            cards,
            checkout: None,
        };
        durable.channels.push(channel(vec![claude, codex, ended]));
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));
        for (card, provider, state) in [
            (claude, Provider::Claude, ActivityState::Idle),
            (codex, Provider::Codex, ActivityState::Idle),
            // A native chat may report this during startup or reconnection.
            (ended, Provider::Claude, ActivityState::Unknown),
        ] {
            app.sidebar_state
                .set_card_activity(card, Activity::new(provider, state));
        }

        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert_eq!(row.members.len(), 2);
        assert_eq!(
            row.tooltip_for_test(),
            "Investigation\nClaude Code, idle; Codex, idle; 1 other chat"
        );
        assert!(
            row.accessible_name_for_test().starts_with(
                "Open channel Investigation, Claude Code, idle; Codex, idle; 1 other chat"
            ),
            "{}",
            row.accessible_name_for_test()
        );

        Arc::make_mut(&mut app.durable).channels[0] = channel(vec![claude, shell]);
        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert_eq!(row.members.len(), 2);
        assert_eq!(
            row.tooltip_for_test(),
            "Investigation\nClaude Code, idle; Terminal"
        );
        assert_eq!(
            row.accessible_name_for_test(),
            "Open channel Investigation, Claude Code, idle; Terminal"
        );

        // Nobody in it: the chat count.
        app.sidebar_state.clear_agent_activity(claude);
        app.sidebar_state.clear_agent_activity(codex);
        Arc::make_mut(&mut app.durable).channels[0] = channel(vec![claude, codex, ended]);
        app.refresh_sidebar_channels();
        let row = &app.sidebar_model.projects[0].channels[0];
        assert!(row.members.is_empty());
        assert_eq!(row.tooltip_for_test(), "Investigation · 3 chats");
    }

    #[test]
    fn empty_channels_delete_without_confirmation_even_with_closed_cards() {
        for closed_card in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let id = ChannelId::new();
            let durable = Arc::make_mut(&mut app.durable);
            let cards = if closed_card {
                let mut card = durable.cards[0].clone();
                card.id = CardId::new();
                card.kind = CardKind::Chat(chat_session());
                card.existence = super::super::project_ui::removed_existence("closed fixture");
                let ids = vec![card.id];
                durable.cards.push(card);
                ids
            } else {
                Vec::new()
            };
            durable.channels.push(ProjectChannel {
                title_source: Default::default(),
                id,
                project_id: ProjectId::new(),
                title: "Empty".into(),
                ordinal: 0,
                shared: false,
                cards,
                focused: None,
                checkout: None,
            });
            let _ = app.handle_channel_ui(Action::Delete(id));
            assert!(!app.durable.channels.iter().any(|channel| channel.id == id));
            assert!(!app.channel_ui.modal_open());
        }
    }

    #[test]
    fn a_channel_with_a_cli_terminal_still_requires_confirmation() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = ChannelId::new();
        let card = app.durable.cards[0].id;
        assert!(matches!(app.durable.cards[0].kind, CardKind::Terminal(_)));
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id,
                project_id: ProjectId::new(),
                title: "CLI".into(),
                ordinal: 0,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        let _ = app.handle_channel_ui(Action::Delete(id));
        assert_eq!(
            app.channel_ui
                .dialog
                .as_ref()
                .unwrap()
                .consent
                .conversations,
            1
        );
        assert!(app.durable.channels.iter().any(|channel| channel.id == id));
    }

    /// `channel_with_a_conversation`, plus an editor pane in the doomed
    /// channel holding `runtime`'s work.
    fn channel_with_an_editor(
        runtime: impl FnOnce(CardId) -> crate::repository_widget::RepositoryRuntime,
    ) -> (Cagents, ChannelId, CardId, CardId) {
        let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
        let editor = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let mut state = durable.cards[0].clone();
        state.id = editor;
        state.title = "project".into();
        state.kind = CardKind::Repository(crate::model::RepositoryView {
            project: durable.channels[0].project_id,
            repository: "/repo/.git".into(),
            worktree: "/repo".into(),
            selected_file: None,
        });
        durable.cards.push(state);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .cards
            .push(editor);
        app.cards
            .insert(editor, CardRuntime::Repository(Box::new(runtime(editor))));
        (app, doomed, conversation, editor)
    }

    fn channel_exists(app: &Cagents, id: ChannelId) -> bool {
        app.durable.channels.iter().any(|channel| channel.id == id)
    }

    /// Deleting a channel never silently takes an editor's unsaved or
    /// in-flight work with it: every route asks first or refuses, and the
    /// confirmation names the file and offers Save before anything closes.
    #[test]
    fn unsaved_or_saving_editors_block_silent_channel_deletion() {
        use crate::repository_widget::RepositoryRuntime;
        for runtime in [
            RepositoryRuntime::dirty_fixture as fn(CardId) -> RepositoryRuntime,
            |card| RepositoryRuntime::post_persist_failure_fixture(card).0,
        ] {
            // With no conversation left in it, the pointer Delete used to
            // delete the channel at once.
            let (mut app, doomed, conversation, editor) = channel_with_an_editor(runtime);
            Arc::make_mut(&mut app.durable)
                .channels
                .iter_mut()
                .find(|channel| channel.id == doomed)
                .unwrap()
                .cards
                .retain(|card| *card != conversation);
            drop(app.handle_channel_ui(Action::Delete(doomed)));
            let dialog = app.channel_ui.dialog.as_ref().expect("deletion asks first");
            assert_eq!(dialog.consent.conversations, 0);
            assert_eq!(dialog.consent.unsaved, vec![(editor, "notes.txt".into())]);
            assert_eq!(
                unsaved_editors_notice(&dialog.consent.unsaved).as_deref(),
                Some(
                    "\"notes.txt\" has unsaved changes. You can save or discard them before the channel is deleted."
                )
            );

            // Confirming hands the editor to its own Save / Discard / Cancel
            // question; the channel and the editor are both still there.
            drop(app.handle_channel_ui(Action::ConfirmDelete));
            assert!(channel_exists(&app, doomed));
            assert!(app.dirty_repository_close.as_ref().is_some_and(|close| {
                close.card == editor && close.intent == DirtyCloseIntent::Channel(doomed)
            }));
            assert!(app.editor_holds_unsaved_work(editor));

            // Routes with no dialog of their own, such as a group deletion or
            // a retry, refuse rather than discard the editor.
            drop(app.delete_channel(doomed));
            assert!(channel_exists(&app, doomed) && !app.channel_ui.is_deleting(doomed));
            assert!(app.editor_holds_unsaved_work(editor));
            let deadline = Instant::now() + CHANNEL_DELETE_START_TIMEOUT;
            app.channel_ui.deleting.insert(
                doomed,
                PendingDeletion {
                    deadline,
                    requested_here: true,
                },
            );
            drop(app.handle_channel_ui(Action::RetryDelete(doomed, deadline)));
            assert!(channel_exists(&app, doomed) && app.editor_holds_unsaved_work(editor));
            assert!(
                app.channel_ui.failed.contains_key(&doomed),
                "a deletion already under way reports the refusal on its row"
            );
        }
    }

    /// A channel's sessions close on its own device: one that is away
    /// refuses the deletion with why, and nothing goes to the primary.
    #[test]
    fn a_channel_on_a_device_that_is_away_closes_nothing_on_the_primary() {
        use crate::app::device_keys::{away, place_card_on};
        use cosmic::iced::futures::StreamExt;
        let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
        place_card_on(&mut app, conversation, away());
        assert_eq!(app.channel_device(doomed), away());
        let task = app.close_deleted_channel_sessions(doomed);
        let mut results = Vec::new();
        super::super::tests::current_thread_runtime().block_on(async {
            let mut stream = iced::runtime::task::into_stream(task).expect("the close runs");
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChannelUi(
                    Action::SessionsClosed(id, _, result),
                ))) = action
                {
                    results.push((id, result));
                }
            }
        });
        assert_eq!(
            results,
            [(
                doomed,
                Err(crate::device::DeviceUnavailable(away()).to_string())
            )]
        );
    }

    /// An editor that picks up unsaved work while the channel's sessions
    /// close stops the deletion at its completion.
    #[test]
    fn unsaved_work_arriving_while_sessions_close_fails_the_deletion() {
        use crate::repository_widget::RepositoryRuntime;
        let (mut app, doomed, _conversation, editor) = channel_with_an_editor(|card| {
            RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0
        });
        assert!(!app.editor_holds_unsaved_work(editor));
        drop(app.handle_channel_ui(Action::Delete(doomed)));
        drop(app.handle_channel_ui(Action::ConfirmDelete));
        assert!(app.channel_ui.is_deleting(doomed));

        app.cards.insert(
            editor,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(editor))),
        );
        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Ok(()),
        )));
        assert!(channel_exists(&app, doomed));
        assert!(app.channel_ui.failed.contains_key(&doomed));
        assert!(app.editor_holds_unsaved_work(editor));
    }

    /// Each named editor is asked in turn; cancelling any of them keeps the
    /// channel, even after another was discarded.
    #[test]
    fn every_unsaved_editor_is_resolved_before_the_channel_goes() {
        use crate::repository_widget::RepositoryRuntime;
        let (mut app, doomed, _conversation, first) =
            channel_with_an_editor(RepositoryRuntime::dirty_fixture);
        let second = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let mut state = durable
            .cards
            .iter()
            .find(|card| card.id == first)
            .unwrap()
            .clone();
        state.id = second;
        durable.cards.push(state);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .cards
            .push(second);
        app.cards.insert(
            second,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(second))),
        );

        drop(app.handle_channel_ui(Action::Delete(doomed)));
        assert_eq!(
            app.channel_ui
                .dialog
                .as_ref()
                .unwrap()
                .consent
                .unsaved
                .len(),
            2
        );
        drop(app.handle_channel_ui(Action::ConfirmDelete));
        assert!(
            app.dirty_repository_close
                .as_ref()
                .is_some_and(|close| close.card == first)
        );
        drop(app.update(Message::DiscardAndCloseRepository(first)));
        assert!(
            app.dirty_repository_close
                .as_ref()
                .is_some_and(|close| close.card == second)
        );
        assert!(!app.channel_ui.is_deleting(doomed));
        drop(app.update(Message::CancelRepositoryClose));
        assert!(app.channel_ui.resolving.is_none());
        assert!(channel_exists(&app, doomed) && !app.channel_ui.is_deleting(doomed));
        assert!(app.editor_holds_unsaved_work(second));
    }

    #[test]
    fn discarding_the_named_editor_completes_the_confirmed_deletion_and_cancel_keeps_it() {
        use crate::repository_widget::RepositoryRuntime;
        for discard in [true, false] {
            let (mut app, doomed, _conversation, editor) =
                channel_with_an_editor(RepositoryRuntime::dirty_fixture);
            drop(app.handle_channel_ui(Action::Delete(doomed)));
            drop(app.handle_channel_ui(Action::ConfirmDelete));
            if discard {
                drop(app.update(Message::DiscardAndCloseRepository(editor)));
                assert!(app.dirty_repository_close.is_none());
                assert!(
                    app.channel_ui.is_deleting(doomed),
                    "the deletion the user confirmed goes ahead"
                );
            } else {
                drop(app.update(Message::CancelRepositoryClose));
                assert!(app.channel_ui.resolving.is_none());
                assert!(!app.channel_ui.is_deleting(doomed));
                assert!(channel_exists(&app, doomed) && app.editor_holds_unsaved_work(editor));
            }
        }
    }

    /// The confirmation's account of the channel is fixed when it opens. A
    /// pane that arrives or changes source meanwhile is not deleted on the
    /// strength of a dialog that never showed it.
    #[test]
    fn deletion_consent_is_fixed_when_the_confirmation_opens() {
        let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
        drop(app.handle_channel_ui(Action::Delete(doomed)));
        let shown = app.channel_ui.dialog.as_ref().unwrap().consent.clone();
        assert_eq!(shown.conversations, 1);

        // Another window adds a second conversation while the dialog is open.
        let arrival = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let mut chat = durable.cards[0].clone();
        chat.id = arrival;
        chat.kind = CardKind::Chat(chat_session());
        durable.cards.push(chat);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .cards
            .push(arrival);
        // The open dialog still reports what it was opened with.
        assert_eq!(app.channel_ui.dialog.as_ref().unwrap().consent, shown);

        drop(app.handle_channel_ui(Action::ConfirmDelete));
        assert!(!app.channel_ui.is_deleting(doomed), "nothing is closed");
        let refreshed = app.channel_ui.dialog.as_ref().expect("asked again");
        assert!(refreshed.changed);
        assert_eq!(refreshed.consent.conversations, 2);
        assert!(
            refreshed
                .consent
                .panes
                .iter()
                .any(|(card, _)| *card == arrival)
        );

        // A pane whose session is replaced is a change too.
        let refreshed = refreshed.consent.clone();
        let durable = Arc::make_mut(&mut app.durable);
        let state = durable
            .cards
            .iter_mut()
            .find(|card| card.id == conversation)
            .unwrap();
        state.kind = CardKind::Chat(chat_session());
        drop(app.handle_channel_ui(Action::ConfirmDelete));
        assert!(!app.channel_ui.is_deleting(doomed));
        assert_ne!(app.channel_ui.dialog.as_ref().unwrap().consent, refreshed);

        // Confirming what is now shown deletes it.
        drop(app.handle_channel_ui(Action::ConfirmDelete));
        assert!(app.channel_ui.is_deleting(doomed));
    }

    /// A window whose active channel, "Investigation", holds a live
    /// conversation, beside an empty "Migration": (window, doomed, survivor,
    /// conversation).
    pub(in crate::app) fn channel_with_a_conversation() -> (Cagents, ChannelId, ChannelId, CardId) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let doomed = ChannelId::new();
        let survivor = ChannelId::new();
        let conversation = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let mut chat = durable.cards[0].clone();
        chat.id = conversation;
        chat.kind = crate::model::CardKind::Chat(chat_session());
        chat.title = "Explain the parser".into();
        durable.cards.push(chat);
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: doomed,
            project_id: project,
            title: "Investigation".into(),
            ordinal: 0,
            shared: false,
            cards: vec![conversation],
            focused: Some(conversation),
            checkout: None,
        });
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: survivor,
            project_id: project,
            title: "Migration".into(),
            ordinal: 0,
            shared: false,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        });
        durable.active_channel = Some(doomed);
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            vec![crate::sidebar::SidebarWorktree::from_durable(
                crate::model::WorktreeId::new(),
                "/repo".into(),
                Some("main".into()),
            )],
            Vec::new(),
        ));
        app.refresh_sidebar_channels();
        (app, doomed, survivor, conversation)
    }

    /// `channel_with_a_conversation` with `extra` more empty channels in its
    /// project, ranked below the active one: (window, every channel, the
    /// conversation).
    fn project_of_channels(extra: usize) -> (Cagents, Vec<ChannelId>, CardId) {
        let (mut app, doomed, survivor, conversation) = channel_with_a_conversation();
        let project = app.sidebar_model.projects.last().unwrap().id;
        let mut channels = vec![doomed, survivor];
        for ordinal in 0..extra {
            let id = ChannelId::new();
            Arc::make_mut(&mut app.durable)
                .channels
                .push(ProjectChannel {
                    title_source: Default::default(),
                    id,
                    project_id: project,
                    title: format!("Channel {ordinal}"),
                    ordinal: 0,
                    shared: false,
                    cards: Vec::new(),
                    focused: None,
                    checkout: None,
                });
            channels.push(id);
        }
        for channel in &mut Arc::make_mut(&mut app.durable).channels {
            if channel.project_id == project {
                channel.shared = true;
            }
        }
        app.refresh_sidebar_channels();
        (app, channels, conversation)
    }

    /// A member closed before the deletion leaves the channel when the
    /// workspace leaves it. The close captures the channel as the leave left
    /// it, so its receipt retires the channel rather than refusing it as
    /// changed.
    #[test]
    fn a_member_the_leave_prunes_does_not_refuse_the_close() {
        let (mut app, doomed, _survivor, _conversation) = channel_with_a_conversation();
        let closed = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let mut card = durable.cards[0].clone();
        card.id = closed;
        card.existence = super::super::project_ui::removed_existence("closed before");
        durable.cards.push(card);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .cards
            .push(closed);

        drop(app.delete_channel(doomed));
        assert!(
            !app.durable
                .channels
                .iter()
                .find(|channel| channel.id == doomed)
                .unwrap()
                .cards
                .contains(&closed),
            "leaving the channel pruned its closed member"
        );
        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Ok(()),
        )));
        assert!(!app.channel_ui.failed.contains_key(&doomed));
        assert!(!channel_exists(&app, doomed), "the channel retired");
    }

    /// Closing a project takes all its channels in one pass. However many it
    /// holds, the sidebar is projected and the workspace saved as often as for
    /// one, and the workspace lands once, on the project's worktree, rather
    /// than visiting each doomed channel on the way.
    #[test]
    fn closing_a_project_retires_its_channels_in_one_pass() {
        use super::super::terminal_output_tests::{persists, sidebar_refreshes};
        let close = |extra| {
            let (mut app, channels, conversation) = project_of_channels(extra);
            // With no session to close, every channel retires at once.
            Arc::make_mut(&mut app.durable)
                .channels
                .iter_mut()
                .find(|channel| channel.id == channels[0])
                .unwrap()
                .cards
                .retain(|card| *card != conversation);
            let (saved, refreshed) = (persists(), sidebar_refreshes());
            drop(app.close_shared_project(Path::new("/repo"), &[]));
            let counts = (persists() - saved, sidebar_refreshes() - refreshed);
            assert!(channels.iter().all(|id| !channel_exists(&app, *id)));
            assert!(
                channels
                    .iter()
                    .all(|id| app.channel_ui.deleted.contains(id))
            );
            assert!(!app.channel_ui.deletion_running());
            assert_eq!(app.durable.active_channel, None);
            assert_eq!(app.active_workspace.as_deref(), Some(Path::new("/repo")));
            counts
        };
        let one = close(0);
        assert_eq!(one.1, 2, "the rows show the deletion, then the retirement");
        assert_eq!(close(6), one, "eight channels cost what two do");
    }

    fn channel_with_starting_terminal() -> (Cagents, ChannelId, CardId) {
        let (mut app, doomed, _survivor, card) = channel_with_a_conversation();
        let mut terminal = *super::close_tests::paired_source().terminal.unwrap();
        terminal.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: terminal.launch.clone(),
            last_exit: None,
        };
        app.card_state_mut(card).unwrap().kind = CardKind::Terminal(terminal);
        app.cards.insert(card, CardRuntime::Loading);
        app.begin_terminal_start(card);
        assert!(app.pending_terminal_spawn(card));

        (app, doomed, card)
    }

    #[test]
    fn channel_deletion_times_out_a_start_and_can_retry_after_it_settles() {
        let (mut app, doomed, card) = channel_with_starting_terminal();
        drop(app.delete_channel(doomed));
        let deadline = app.channel_ui.deleting[&doomed].deadline;
        drop(app.poll_channel_deletion(doomed, deadline, deadline - Duration::from_millis(1)));
        assert!(app.channel_ui.is_deleting(doomed));
        assert!(!app.channel_ui.closing_sessions(doomed));

        drop(app.poll_channel_deletion(doomed, deadline, deadline));
        assert!(channel_exists(&app, doomed));
        assert!(!app.channel_ui.is_deleting(doomed));
        assert!(app.channel_ui.failed[&doomed].contains("did not finish starting"));
        assert!(app.card_state(card).unwrap().existence.is_open());

        drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
        let retry = app.channel_ui.deleting[&doomed].deadline;
        assert!(!app.channel_ui.failed.contains_key(&doomed));
        drop(app.poll_channel_deletion(doomed, deadline, retry));
        assert!(
            app.channel_ui.is_deleting(doomed),
            "a callback for the expired attempt is ignored"
        );

        drop(app.finish_terminal_start(card));
        drop(app.poll_channel_deletion(doomed, retry, Instant::now()));
        assert!(app.channel_ui.closing_sessions(doomed));
    }

    #[test]
    fn a_timed_out_channel_survives_reconciliation_during_project_removal() {
        let (mut app, doomed, card) = channel_with_starting_terminal();
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .shared = true;
        app.workspace_model.identity = uuid::Uuid::new_v4();
        drop(app.close_shared_project(Path::new("/repo"), &[]));
        let deadline = app.channel_ui.deleting[&doomed].deadline;
        drop(app.poll_channel_deletion(doomed, deadline, deadline));
        drop(app.reconcile_workspace_model());
        assert!(channel_exists(&app, doomed));
        drop(app.retire_registry_removed_channel(doomed));
        assert!(channel_exists(&app, doomed));
        let deletion = app.sidebar_model.projects[0]
            .channels
            .iter()
            .find(|row| row.id == doomed)
            .unwrap()
            .deletion
            .clone();
        assert!(matches!(
            deletion,
            Some(RowDeletion::Failed {
                can_keep: false,
                ..
            })
        ));
        drop(app.handle_channel_ui(Action::DismissFailed(doomed)));
        assert!(app.channel_ui.failed.contains_key(&doomed));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.project_ui.close_in_flight.is_empty());
        drop(app.finish_terminal_start(card));
        drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
        assert!(app.channel_ui.closing_sessions(doomed));
    }

    /// Each channel of a closing project that still has sessions waits for
    /// its own close while the rest retire together. A refused close keeps
    /// that channel, and only it, to retry, and the project with it.
    #[test]
    fn a_closing_projects_refused_channel_stays_retryable_alone() {
        let (mut app, channels, conversation) = project_of_channels(2);
        let doomed = channels[0];
        let project = app.sidebar_model.projects.last().unwrap().id;
        drop(app.close_shared_project(Path::new("/repo"), &[]));
        assert!(channel_exists(&app, doomed) && app.channel_ui.is_deleting(doomed));
        assert!(channels[1..].iter().all(|id| !channel_exists(&app, *id)));
        assert_eq!(app.active_workspace.as_deref(), Some(Path::new("/repo")));

        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Err("the daemon refused".into()),
        )));
        assert!(channel_exists(&app, doomed));
        assert!(app.channel_ui.failed.contains_key(&doomed));
        assert!(app.card_state(conversation).unwrap().existence.is_open());
        assert!(app.project_ui.closing.contains_key(&project));
        assert!(
            !app.project_ui.close_in_flight.contains(&project),
            "the project waits for its channel"
        );

        drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
        assert!(app.channel_ui.is_deleting(doomed));
        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Ok(()),
        )));
        assert!(!channel_exists(&app, doomed));
        assert!(
            app.project_ui.close_in_flight.contains(&project),
            "the last channel's retirement resumes the project's close"
        );
    }

    #[test]
    fn deleting_a_channel_cancels_stuck_chat_starts_and_pending_admissions_immediately() {
        let (mut app, doomed, _survivor, card) = channel_with_a_conversation();
        let session = super::close_tests::paired_source();
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(session.clone());
        Arc::make_mut(&mut app.durable)
            .pending_chat_admissions
            .insert(card, session.clone());
        drop(app.attach_shared_chat(card, session));
        assert!(app.chat_start_in_flight(card));
        assert!(app.durable.pending_chat_admissions.contains_key(&card));

        drop(app.delete_channel(doomed));
        assert!(
            !app.chat_start_in_flight(card),
            "explicit channel deletion cancels in-flight/stuck chat starts immediately"
        );
        assert!(
            !app.durable.pending_chat_admissions.contains_key(&card),
            "unadmitted pending chat admissions are cleared immediately on deletion"
        );
        assert!(
            app.channel_ui.closing_sessions(doomed),
            "deletion proceeds straight to closing sessions without waiting on start timeout"
        );
        assert!(app.channel_ui.failed.is_empty());

        let operation = app.channel_ui.close_operation(doomed);
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
        assert!(app.channel_ui.failed.is_empty());
        assert!(!channel_exists(&app, doomed));
    }

    #[test]
    fn benign_chat_descriptor_churn_during_close_does_not_fail_channel_deletion() {
        use crate::model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalContinuity,
            TerminalExit,
        };

        let (mut app, doomed, _survivor, card) = channel_with_a_conversation();
        let mut paired = super::close_tests::paired_source();
        paired.launch.session_id = None;
        paired.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        paired.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
            socket: "/owned/control.sock".into(),
            allocator: HostSessionProof {
                host_session_id: HostSessionId::new("owner"),
                host_incarnation: HostIncarnation::new("incarnation"),
                boot_id: BootId::new("boot"),
            },
        });
        paired.proof = Some(HostSessionProof {
            host_session_id: HostSessionId::new("owner"),
            host_incarnation: HostIncarnation::new("incarnation"),
            boot_id: BootId::new("boot"),
        });
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(paired.clone());

        drop(app.delete_channel(doomed));
        assert!(app.channel_ui.closing_sessions(doomed));
        let operation = app.channel_ui.close_operation(doomed);

        // Simulate benign teardown projection churn while closing:
        // continuity downgraded, listener/proof cleared, recorded session_id
        // arrived, and paired terminal transitioned to Exited.
        let mut churned = paired.clone();
        churned.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        churned.owned_codex_listener = None;
        churned.proof = None;
        churned.launch.session_id = Some("recorded-session".into());
        if let Some(terminal) = churned.terminal.as_mut() {
            terminal.continuity = TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 0,
                },
            };
        }
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(churned);

        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
        assert!(
            app.channel_ui.failed.is_empty(),
            "benign teardown churn must not fail channel deletion: {:?}",
            app.channel_ui.failed
        );
        assert!(!channel_exists(&app, doomed));

        // A genuinely replaced conversation (different ID or different recorded
        // session_id) must still refuse.
        let mut replaced = paired.clone();
        replaced.id = crate::model::TerminalId::new();
        assert!(!closed_channel_source_matches(
            &CardKind::Chat(paired.clone()),
            &CardKind::Chat(replaced)
        ));
        let mut recorded = paired.clone();
        recorded.launch.session_id = Some("session-a".into());
        let mut different_recorded = recorded.clone();
        different_recorded.launch.session_id = Some("session-b".into());
        assert!(!closed_channel_source_matches(
            &CardKind::Chat(recorded),
            &CardKind::Chat(different_recorded)
        ));

        // Live-owner promotion or incarnation replacement on the same ID must
        // never pass as benign teardown churn.
        let mut bare = paired.clone();
        bare.proof = None;
        bare.owned_codex_listener = None;
        bare.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        let mut promoted_proof = bare.clone();
        promoted_proof.proof = paired.proof.clone();
        assert!(!closed_channel_source_matches(
            &CardKind::Chat(bare.clone()),
            &CardKind::Chat(promoted_proof)
        ));
        let mut promoted_listener = bare.clone();
        promoted_listener.owned_codex_listener = paired.owned_codex_listener.clone();
        assert!(!closed_channel_source_matches(
            &CardKind::Chat(bare.clone()),
            &CardKind::Chat(promoted_listener)
        ));
        let mut promoted_continuity = bare.clone();
        promoted_continuity.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        assert!(!closed_channel_source_matches(
            &CardKind::Chat(bare),
            &CardKind::Chat(promoted_continuity)
        ));
        let mut new_incarnation = paired.clone();
        new_incarnation.proof = Some(HostSessionProof {
            host_session_id: HostSessionId::new("owner"),
            host_incarnation: HostIncarnation::new("incarnation-2"),
            boot_id: BootId::new("boot"),
        });
        assert!(!closed_channel_source_matches(
            &CardKind::Chat(paired),
            &CardKind::Chat(new_incarnation)
        ));
    }

    #[test]
    fn already_gone_close_errors_are_distinguished_from_real_daemon_refusals() {
        for benign in [
            "Session not found",
            "Conversation already closed",
            "Owner already retired",
            "The conversation is not hosted",
            "Process already exited",
        ] {
            assert!(
                is_already_gone_close_error(benign),
                "expected benign already-gone error: {benign}"
            );
        }
        for real in [
            "the daemon refused",
            "The native actor still owns work; use its existing close path",
            "fixture retirement unavailable",
            "Cannot reach the daemon to close sessions",
        ] {
            assert!(
                !is_already_gone_close_error(real),
                "real refusal must not be treated as already gone: {real}"
            );
        }
    }

    #[test]
    fn peer_project_close_resumes_after_channel_editor_is_clean() {
        use crate::repository_widget::{EditorAction, EditorEdit, RepositoryRuntime};

        let (mut app, registered, conversation, editor) = channel_with_an_editor(|card| {
            RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0
        });
        let project = app.sidebar_model.projects.last().unwrap().id;
        let repository = PathBuf::from("/repo");
        let unpublished = app.durable.channels[1].id;
        let unpublished_card = CardId::new();
        let mut unpublished_state = app.card_state(conversation).unwrap().clone();
        unpublished_state.id = unpublished_card;
        unpublished_state.kind = CardKind::Chat(chat_session());
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(unpublished_state.clone());
        durable.channels[1].cards.push(unpublished_card);
        durable.channels[1].focused = Some(unpublished_card);
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: editor,
                action: EditorAction::Edit(EditorEdit::Insert('!')),
            })),
        );
        assert!(app.editor_holds_unsaved_work(editor));

        drop(app.close_shared_project(&repository, &[registered]));
        drop(app.retire_registry_removed_channel(registered));
        assert!(app.channel_ui.was_deleted(registered));
        assert!(app.editor_holds_unsaved_work(editor));
        assert!(!app.channel_ui.is_deleting(registered));
        assert!(!app.channel_ui.failed.contains_key(&registered));
        assert!(!app.project_ui.close_in_flight.contains(&project));

        drop(app.update(Message::Repository(RepositoryAction::Undo { card: editor })));
        assert!(!app.editor_holds_unsaved_work(editor));
        assert!(app.channel_ui.closing_sessions(registered));

        drop(app.handle_channel_ui(Action::SessionsClosed(
            registered,
            app.channel_ui.close_operation(registered),
            Ok(()),
        )));
        assert!(!channel_exists(&app, registered));
        assert!(app.project_ui.close_in_flight.contains(&project));
        let generation = app.project_ui.close_generation[&project];
        drop(
            app.handle_project_action(project_ui::Action::ProjectSessionsClosed(
                project,
                generation,
                Ok(project_ui::ProjectSessionClosure::for_roots(vec![
                    repository,
                ])),
            )),
        );
        assert!(app.sidebar_model.project(project).is_none());
        assert!(app.channel_ui.was_deleted(registered));
        assert!(channel_exists(&app, unpublished));
        assert_eq!(app.card_state(unpublished_card), Some(&unpublished_state));
    }

    #[test]
    fn peer_project_close_waits_for_an_accepted_pane_close() {
        use crate::repository_widget::{EditorAction, EditorEdit, RepositoryRuntime};

        let (mut app, registered, _, editor) = channel_with_an_editor(|card| {
            RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0
        });
        let pane = WorkspaceCard::new(editor, "Editor", CardWidth::Fraction(0.5)).unwrap();
        app.workspace.add_card(pane, 1, true).unwrap();
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: editor,
                action: EditorAction::Edit(EditorEdit::Insert('!')),
            })),
        );
        assert!(app.editor_holds_unsaved_work(editor));
        drop(app.close_shared_project(Path::new("/repo"), &[registered]));
        // A pane's ordinary close has reserved the strip but has yet to run
        // CommitClose when the editor reports that its buffer is clean.
        app.workspace.request_close(editor).unwrap();
        drop(app.update(Message::Repository(RepositoryAction::Undo { card: editor })));
        assert!(!app.editor_holds_unsaved_work(editor));
        assert!(!app.channel_ui.is_deleting(registered));
        assert_eq!(app.workspace.pending_close().unwrap().unmounting, editor);

        drop(app.update(Message::CommitClose(editor)));
        assert!(!app.card_state(editor).unwrap().existence.is_open());
        assert!(app.channel_ui.closing_sessions(registered));
    }

    /// Removing a project removes its channels from the registry while this
    /// window is still closing their sessions. The window's own deletion
    /// finishes each one, rather than retiring it as a peer's deletion and
    /// then refusing its own receipt as changed (#4492).
    #[test]
    fn a_project_removal_finishes_its_channels_as_this_windows_deletion() {
        use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
        use crate::workspace_model::{ModelEdit, delta::EditEffects};
        let (mut app, channels, conversation) = project_of_channels(0);
        let doomed = channels[0];
        let project = app.sidebar_model.projects.last().unwrap().id;
        let repository = PathBuf::from("/repo");
        drop(app.close_shared_project(&repository, &[]));
        assert!(app.channel_ui.closing_sessions(doomed));
        let operation = app.channel_ui.close_operation(doomed);
        let sequence = app.workspace_model.sequence + 1;
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence,
            edit: ModelEdit::CloseConfirmedProject {
                repository: repository.clone(),
                channels: channels.iter().copied().collect(),
            },
            changes: EdgeChanges {
                identity: Some(app.workspace_model.identity),
                effects: EditEffects {
                    removed_projects: vec![repository],
                    removed_channels: channels.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
        }));
        assert!(
            channel_exists(&app, doomed) && app.channel_ui.is_deleting(doomed),
            "the deletion under way owns the channel"
        );

        app.status = None;
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(!channel_exists(&app, doomed));
        assert!(!app.channel_ui.deletion_unsettled());
        assert!(!app.card_state(conversation).unwrap().existence.is_open());
        assert!(
            app.project_ui.close_in_flight.contains(&project),
            "the project's close goes on"
        );
    }

    #[test]
    fn a_replayed_creation_of_a_closed_project_channel_closes_its_session() {
        use super::super::workspace_model_sync::ModelUpdate;
        use crate::workspace_model::delta::{EditEffects, EditReceipt};

        let (mut app, id, _, card) = channel_with_a_conversation();
        app.workspace_model.identity = uuid::Uuid::new_v4();
        drop(app.apply_workspace_model_update(ModelUpdate::Committed {
            receipt: EditReceipt {
                identity: app.workspace_model.identity,
                sequence: app.workspace_model.sequence + 1,
                effects: EditEffects {
                    removed_channels: vec![id],
                    ..Default::default()
                },
            },
            edit: ModelEdit::CreateChannel {
                id,
                repository: "/repo".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            },
            views: Default::default(),
        }));
        assert!(app.channel_ui.closing_sessions(id));
        assert!(app.card_state(card).unwrap().existence.is_open());
        drop(app.handle_channel_ui(Action::SessionsClosed(
            id,
            app.channel_ui.close_operation(id),
            Err("fixture refused the close".into()),
        )));
        drop(app.reconcile_workspace_model());
        assert!(channel_exists(&app, id));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.project_ui.closing.is_empty());
        let row = app.sidebar_model.projects[0]
            .channels
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert!(matches!(
            row.deletion,
            Some(RowDeletion::Failed {
                can_keep: false,
                ..
            })
        ));
        drop(app.handle_channel_ui(Action::DismissFailed(id)));
        assert!(app.channel_ui.failed.contains_key(&id));
        drop(app.handle_channel_ui(Action::RetryFailed(id)));
        drop(app.handle_channel_ui(Action::SessionsClosed(
            id,
            app.channel_ui.close_operation(id),
            Ok(()),
        )));
        assert!(!channel_exists(&app, id));
        assert!(!app.card_state(card).unwrap().existence.is_open());
    }

    /// Another window can delete a channel, or remove its project, while
    /// this window is already deleting it. The registry drops the channel's
    /// shared view with it, after this window captured its panes as shared;
    /// the deletion still finishes as this window's own (#4492).
    #[test]
    fn a_channel_the_registry_drops_mid_deletion_finishes_its_deletion() {
        use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
        use crate::workspace_model::{
            ModelEdit,
            delta::{EditEffects, ViewChanges},
            views::{Pane, Scope, View},
        };
        let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
        let card = app.card_state(conversation).unwrap().clone();
        app.workspace_model.views.push(View {
            scope: Scope::Channel(doomed),
            revision: 1,
            panes: vec![Pane::from_card(&card, Some("/repo".into())).unwrap()],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });
        drop(app.delete_channel(doomed));
        assert!(app.channel_ui.closing_sessions(doomed));
        let operation = app.channel_ui.close_operation(doomed);

        let sequence = app.workspace_model.sequence + 1;
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence,
            edit: ModelEdit::DeleteChannel { id: doomed },
            changes: EdgeChanges {
                identity: Some(app.workspace_model.identity),
                views: ViewChanges {
                    sequence,
                    removed: vec![(Scope::Channel(doomed), 1)],
                    ..Default::default()
                },
                effects: EditEffects {
                    removed_channels: vec![doomed],
                    ..Default::default()
                },
            },
        }));
        assert!(channel_exists(&app, doomed) && app.channel_ui.is_deleting(doomed));
        assert!(
            !app.workspace_model
                .views
                .iter()
                .any(|view| view.scope == Scope::Channel(doomed))
        );

        app.status = None;
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(!channel_exists(&app, doomed));
        assert!(!app.channel_ui.deletion_unsettled());
    }

    /// Should anything else retire a channel while its deletion closes its
    /// sessions, the close's receipt finds the deletion done (#4492).
    #[test]
    fn a_channel_retired_while_its_sessions_close_is_not_refused_as_changed() {
        let (mut app, channels, _) = project_of_channels(0);
        let doomed = channels[0];
        drop(app.close_shared_project(Path::new("/repo"), &[]));
        let operation = app.channel_ui.close_operation(doomed);
        drop(app.retire_peer_channel(doomed));
        app.status = None;
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
        assert!(app.status.is_none(), "{:?}", app.status);

        // A close that failed still says so, though no channel is left to
        // retry.
        let (mut app, channels, _) = project_of_channels(0);
        let doomed = channels[0];
        drop(app.close_shared_project(Path::new("/repo"), &[]));
        let operation = app.channel_ui.close_operation(doomed);
        drop(app.retire_peer_channel(doomed));
        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            operation,
            Err("the daemon refused".into()),
        )));
        let notice = app.status.as_ref().expect("the failed close is reported");
        assert_eq!(
            notice.details.as_deref(),
            Some("the daemon refused"),
            "{notice:?}"
        );
    }

    /// Clicking down the channel list changes where this window is and
    /// nothing else, so the clicks are saved once, after the burst, instead of
    /// each one projecting and copying the whole workspace on the UI thread.
    /// Showing a channel on the way back from a change is still saved at once.
    #[test]
    fn opening_channels_from_the_sidebar_saves_once_after_the_burst() {
        use super::super::terminal_output_tests::persists;
        let (mut app, first, second, _) = channel_with_a_conversation();
        let durable = Arc::make_mut(&mut app.durable);
        let mut other = durable.cards[0].clone();
        other.id = CardId::new();
        other.kind = crate::model::CardKind::Chat(chat_session());
        durable.cards.push(other.clone());
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == second)
            .unwrap()
            .cards
            .push(other.id);
        app.refresh_sidebar_channels();
        drop(app.select_channel(first));
        drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));

        let saved = persists();
        let mut armed = None;
        for channel in [second, first, second] {
            drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
                channel_id: channel,
            })));
            assert_eq!(app.durable.active_channel, Some(channel));
            assert_eq!(app.workspace.order().collect::<Vec<_>>().len(), 1);
            assert_eq!(persists(), saved, "a click alone waits for the burst");
            assert!(app.navigation_save.is_some());
            // The burst's first click arms the one timer; later clicks don't
            // push it back, so a long burst is still saved within the delay.
            let generation = *armed.get_or_insert(app.navigation_save_generation);
            assert_eq!(app.navigation_save_generation, generation);
        }
        let burst = app.navigation_save_generation;
        drop(app.update(Message::NavigationSaveDue(burst)));
        assert_eq!(persists(), saved + 1, "the burst is saved once");
        assert!(app.navigation_save.is_none());

        // A timer armed for a burst some other save already wrote does not
        // cut the next burst short.
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: first,
        })));
        drop(app.select_channel(second));
        assert_eq!(persists(), saved + 2, "a programmatic switch saves at once");
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: first,
        })));
        let stale = app.navigation_save_generation - 1;
        drop(app.update(Message::NavigationSaveDue(stale)));
        assert_eq!(persists(), saved + 2, "the earlier burst's timer is spent");
        assert!(app.navigation_save.is_some());
        drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
        assert_eq!(persists(), saved + 3);
        assert_eq!(app.durable.active_channel, Some(first));
    }

    /// The deferred save of a sidebar click writes where the window is, which
    /// the click already projected, so it projects nothing more. A save that
    /// also changes what a channel holds projects everything. The projection
    /// oracle checks both against the full projection.
    #[test]
    fn a_navigation_save_projects_only_what_it_changed() {
        use super::super::terminal_output_tests::projections;
        let (mut app, first, second, _) = channel_with_a_conversation();
        drop(app.select_channel(first));
        drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: second,
        })));
        assert!(app.navigation_save.is_some());
        let projected = projections();
        drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
        assert!(app.navigation_save.is_none(), "the save ran");
        assert_eq!(projections(), projected, "nothing left to project");

        // A pane closed since the click leaves its channel at the save.
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: first,
        })));
        let closed = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == first)
            .unwrap()
            .cards[0];
        app.card_state_mut(closed).unwrap().existence =
            super::super::project_ui::removed_existence("closed by the test");
        let projected = projections();
        drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
        assert!(
            !app.durable
                .channels
                .iter()
                .any(|channel| channel.cards.contains(&closed))
        );
        assert_eq!(projections(), projected + 1, "the channel's panes changed");
    }

    /// A channel's conversations are reachable nowhere else, so deleting one
    /// has to take them with it, say so first, and leave the workspace on a
    /// scope that still exists.
    #[test]
    fn deleting_the_active_channel_retires_its_chats_and_lands_on_a_survivor() {
        let (mut app, doomed, survivor, conversation) = channel_with_a_conversation();
        assert_eq!(app.sidebar_model.projects[0].channels.len(), 2);
        app.chat_ui = super::super::chat_ui::State::with_drafts(HashMap::from([(
            conversation,
            "Channel draft".to_owned(),
        )]));

        // Asking is not doing: a channel holding a live conversation says what
        // it is about to close before it closes anything.
        let _ = app.handle_channel_ui(Action::Delete(doomed));
        assert!(app.modal_is_open(), "deletion confirms before it destroys");
        assert!(
            app.dialog().is_some(),
            "and the confirmation reaches the frame the runtime mounts"
        );
        assert!(app.durable.channels.iter().any(|row| row.id == doomed));

        let _ = app.handle_channel_ui(Action::ConfirmDelete);
        assert!(app.channel_ui.is_deleting(doomed));
        let _ = app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Ok(()),
        ));
        assert!(
            !app.durable.channels.iter().any(|row| row.id == doomed),
            "the confirmed deletion removes the channel"
        );
        assert_eq!(
            app.durable.active_channel,
            Some(survivor),
            "a deleted scope cannot stay selected, so a surviving sibling takes over"
        );
        let chat = app
            .durable
            .cards
            .iter()
            .find(|card| card.id == conversation)
            .expect("the card is tombstoned rather than forgotten");
        assert!(
            !chat.existence.is_open(),
            "a conversation that lived only in the channel goes with it"
        );
        assert_eq!(
            app.persistent_workspace().kept_chat_drafts[&conversation].text,
            "Channel draft"
        );
        assert_eq!(app.sidebar_model.projects[0].channels.len(), 1);
        assert_eq!(
            app.durable.active_worktree, app.active_workspace,
            "the deletion persisted the workspace it left behind"
        );
    }

    /// Under a search, the workspace lands on the neighbour the sidebar
    /// still draws, rather than on a sibling the search hides, which would
    /// leave nothing in the list marked as shown.
    #[test]
    fn deleting_the_active_channel_under_a_search_lands_on_a_drawn_neighbour() {
        for (query, drawn_lands) in [("", false), ("investigation", true)] {
            let (mut app, doomed, survivor, _) = channel_with_a_conversation();
            let project = app.sidebar_model.projects.last().unwrap().id;
            let drawn = ChannelId::new();
            {
                let durable = Arc::make_mut(&mut app.durable);
                for channel in &mut durable.channels {
                    channel.ordinal = if channel.id == doomed { 2 } else { 1 };
                }
                durable.channels.push(ProjectChannel {
                    title_source: Default::default(),
                    id: drawn,
                    project_id: project,
                    title: "Investigation notes".into(),
                    ordinal: 3,
                    shared: false,
                    cards: Vec::new(),
                    focused: None,
                    checkout: None,
                });
            }
            app.refresh_sidebar_channels();
            drop(app.update(Message::Sidebar(SidebarAction::SearchChanged(query.into()))));

            let _ = app.handle_channel_ui(Action::Delete(doomed));
            let _ = app.handle_channel_ui(Action::ConfirmDelete);
            assert_eq!(
                app.durable.active_channel,
                Some(if drawn_lands { drawn } else { survivor }),
                "searching {query:?}"
            );
        }
    }

    /// The confirmation names what deleting closes by what it is.
    #[test]
    fn a_deletion_names_the_conversations_and_terminals_it_closes() {
        let consent = |chats: usize, terminals: usize| Consent {
            panes: (0..chats)
                .map(|_| {
                    (
                        CardId::new(),
                        PaneSource::Chat(crate::model::TerminalId::new()),
                    )
                })
                .chain((0..terminals).map(|_| {
                    (
                        CardId::new(),
                        PaneSource::Terminal(crate::model::TerminalId::new()),
                    )
                }))
                .collect(),
            conversations: chats + terminals,
            unsaved: Vec::new(),
        };
        assert_eq!(consent(0, 0).closes(), None);
        assert_eq!(consent(1, 0).closes().as_deref(), Some("its conversation"));
        assert_eq!(consent(0, 2).closes().as_deref(), Some("its 2 terminals"));
        assert_eq!(
            consent(1, 2).closes().as_deref(),
            Some("its conversation and 2 terminals")
        );
        assert_eq!(
            consent(3, 1).closes().as_deref(),
            Some("its 3 conversations and a terminal")
        );
    }

    /// Confirming a deletion lets the window go on while the channel's
    /// sessions close (#264): the confirmation is gone, the workspace has
    /// already left the channel, and its row says what is happening. A
    /// failure stays on the row, which runs the deletion again.
    #[test]
    fn a_channel_deletion_runs_behind_its_row_and_a_failure_is_retried_from_there() {
        let (mut app, doomed, survivor, _) = channel_with_a_conversation();
        let deletion = |app: &Cagents| {
            app.sidebar_model.projects[0]
                .channels
                .iter()
                .find(|row| row.id == doomed)
                .unwrap()
                .deletion
                .clone()
        };

        let _ = app.handle_channel_ui(Action::Delete(doomed));
        let _ = app.handle_channel_ui(Action::ConfirmDelete);
        assert!(!app.modal_is_open() && app.dialog().is_none());
        assert_eq!(deletion(&app), Some(RowDeletion::Deleting));
        assert_eq!(app.durable.active_channel, Some(survivor));

        // Nothing reopens or deletes it twice while its sessions close.
        let _ = app.handle_channel_ui(Action::Open(doomed));
        assert_eq!(app.durable.active_channel, Some(survivor));
        let _ = app.handle_channel_ui(Action::Delete(doomed));
        assert!(app.dialog().is_none());
        let _ = app.handle_channel_ui(Action::RetryFailed(doomed));
        assert!(app.channel_ui.is_deleting(doomed));

        let _ = app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Err("the daemon is unreachable".into()),
        ));
        assert!(!app.channel_ui.is_deleting(doomed));
        assert_eq!(
            deletion(&app),
            Some(RowDeletion::Failed {
                reason: "the daemon is unreachable".into(),
                can_keep: true,
            })
        );
        assert_eq!(
            app.status
                .as_ref()
                .map(|notice| (notice.message.as_str(), notice.details.as_deref())),
            Some((
                "Could not delete Investigation",
                Some("the daemon is unreachable")
            ))
        );
        assert!(app.durable.channels.iter().any(|row| row.id == doomed));

        let _ = app.handle_channel_ui(Action::RetryFailed(doomed));
        assert_eq!(deletion(&app), Some(RowDeletion::Deleting));
        let _ = app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Err("the daemon is still unreachable".into()),
        ));

        // Asked to delete it again, the dialog says why the last attempt
        // failed, and confirming there retries it.
        let _ = app.handle_channel_ui(Action::Delete(doomed));
        assert_eq!(
            app.channel_ui
                .dialog
                .as_ref()
                .and_then(|dialog| dialog.failure.as_deref()),
            Some("the daemon is still unreachable")
        );
        let _ = app.handle_channel_ui(Action::ConfirmDelete);
        assert_eq!(deletion(&app), Some(RowDeletion::Deleting));
        let _ = app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Ok(()),
        ));
        assert!(!app.durable.channels.iter().any(|row| row.id == doomed));
    }

    /// A failed deletion the user decides to live with is put away from its
    /// row: the channel stays, and its row stops asking. One still under way
    /// is not the row's to dismiss.
    #[test]
    fn channel_close_transport_failure_keeps_the_local_request_visible() {
        use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

        for (requested, already_removed) in [(true, false), (true, true), (false, false)] {
            let (mut app, doomed, _, _) = channel_with_a_conversation();
            if requested {
                drop(app.handle_channel_ui(Action::Delete(doomed)));
                drop(app.handle_channel_ui(Action::ConfirmDelete));
            } else {
                drop(app.delete_project_channels(vec![doomed]));
            }
            if already_removed {
                drop(app.retire_peer_channel(doomed));
            }
            drop(app.handle_channel_ui(Action::SessionsClosed(
                doomed,
                app.channel_ui.close_operation(doomed),
                Err(DAEMON_OUTAGE_ERROR.into()),
            )));
            let notice = app.status.take().unwrap();
            let heading = if already_removed {
                "The channel was removed, but closing its sessions failed"
            } else {
                "Could not delete Investigation"
            };
            assert!(notice.message.starts_with(heading));
            assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !requested);
        }
    }

    /// Retrying a failed deletion withdraws the last attempt's report, so a
    /// retry that then succeeds leaves no failure behind in the notices.
    #[test]
    fn retrying_a_failed_channel_deletion_withdraws_its_report() {
        use crate::app::tests::DAEMON_OUTAGE_ERROR;

        let (mut app, doomed, _, _) = channel_with_a_conversation();
        drop(app.handle_channel_ui(Action::Delete(doomed)));
        drop(app.handle_channel_ui(Action::ConfirmDelete));
        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Err(DAEMON_OUTAGE_ERROR.into()),
        )));
        let report = app.status.take().unwrap();
        assert_eq!(report.key, Some(NoticeKey::ChannelDelete(doomed)));
        assert_eq!(
            report.details.as_deref(),
            Some(format!("Try again once cagents reconnects.\n{DAEMON_OUTAGE_ERROR}").as_str())
        );
        app.notices.record(report.clone());

        drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
        assert!(app.channel_ui.is_deleting(doomed));
        assert!(app.notices.entries.is_empty() && app.status.is_none());

        // Declining the retry from the row puts its report away too.
        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Err(DAEMON_OUTAGE_ERROR.into()),
        )));
        app.notices.record(app.status.take().unwrap());
        drop(app.handle_channel_ui(Action::DismissFailed(doomed)));
        assert!(app.notices.entries.is_empty());
    }

    #[test]
    fn a_failed_channel_deletion_is_dismissed_from_its_row() {
        let (mut app, doomed, _, _) = channel_with_a_conversation();
        let deletion = |app: &Cagents| {
            app.sidebar_model.projects[0]
                .channels
                .iter()
                .find(|row| row.id == doomed)
                .unwrap()
                .deletion
                .clone()
        };

        let _ = app.handle_channel_ui(Action::Delete(doomed));
        let _ = app.handle_channel_ui(Action::ConfirmDelete);
        let _ = app.handle_channel_ui(Action::DismissFailed(doomed));
        assert_eq!(deletion(&app), Some(RowDeletion::Deleting));

        let _ = app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Err("the daemon is unreachable".into()),
        ));
        assert!(matches!(deletion(&app), Some(RowDeletion::Failed { .. })));

        let _ = app.handle_channel_ui(Action::DismissFailed(doomed));
        assert_eq!(deletion(&app), None);
        assert!(app.channel_ui.failed.is_empty());
        assert!(app.durable.channels.iter().any(|row| row.id == doomed));
    }

    #[test]
    fn a_visiting_settings_pane_is_not_what_a_channel_holds() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let channel = ChannelId::new();
        let conversation = CardId::new();
        let settings = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let mut chat = durable.cards[0].clone();
        chat.id = conversation;
        chat.kind = CardKind::Chat(chat_session());
        let mut pane = durable.cards[0].clone();
        pane.id = settings;
        pane.kind = CardKind::Settings;
        pane.title = "Settings".into();
        durable.cards.extend([chat, pane]);
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: ProjectId::new(),
            title: "Investigation".into(),
            ordinal: 0,
            shared: true,
            cards: vec![conversation, settings],
            focused: Some(settings),
            checkout: None,
        });
        app.cards.insert(settings, CardRuntime::Settings);

        // Closing the window's settings pane must not delete a channel that
        // every window shares, and with it their conversations.
        assert!(app.channels_emptied_by(&[settings]).is_empty());
        // Nor does it keep a channel whose conversations are all gone.
        assert_eq!(app.channels_emptied_by(&[conversation]), [channel]);
        assert!(app.channel_has_open_card(channel));
        Arc::make_mut(&mut app.durable).cards[1].existence =
            super::super::project_ui::removed_existence("closed fixture");
        app.sidebar_model.projects.push(SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "project".into(),
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ));
        Arc::make_mut(&mut app.durable).channels[0].project_id = app.sidebar_model.projects[0].id;
        app.refresh_sidebar_channels();
        assert!(
            !app.sidebar_model.projects[0].channels[0].has_panes,
            "the sidebar mutes a channel only settings is visiting"
        );
        Arc::make_mut(&mut app.durable).cards[1].existence =
            super::super::project_ui::removed_existence("closed fixture");
        assert!(!app.channel_has_open_card(channel));

        // When the channel goes, the pane outlives it rather than vanishing
        // from under the user; it is simply nobody's channel any more.
        let _ = app.handle_channel_ui(Action::Delete(channel));
        assert!(!app.durable.channels.iter().any(|row| row.id == channel));
        assert!(app.card_state(settings).unwrap().existence.is_open());
        assert!(matches!(
            app.cards.get(&settings),
            Some(CardRuntime::Settings)
        ));
    }
}

#[cfg(test)]
mod revival_tests;

#[cfg(test)]
pub(in crate::app) mod close_tests {
    use super::*;
    use crate::agent_execution::{
        Agent, HostedSession, Origin, Placement, Spec, Surface, Target as AgentTarget,
    };

    fn conversation(continuity: crate::chat::NativeContinuity) -> crate::chat::Session {
        let mut session = crate::chat::fresh_session(
            crate::agent::Provider::Claude,
            TerminalId::new(),
            "/repo".into(),
            &crate::account::Account::system(crate::agent::Provider::Claude),
        )
        .unwrap();
        session.native_continuity = continuity;
        session
    }

    pub(in crate::app) fn agent(session: &crate::chat::Session) -> Agent {
        let placement = Placement::Channel(ChannelId::new());
        Agent {
            id: crate::model::AgentId::new(),
            name: None,
            origin: Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
            spec: Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                target: AgentTarget {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: Some(placement.clone()),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement,
            session: Some(HostedSession::Chat(session.clone())),
            console: None,
            created_ms: 0,
            closed: false,
        }
    }

    fn proof() -> crate::model::HostSessionProof {
        crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("session"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        }
    }

    fn captured_source() -> crate::chat::Session {
        let mut source = conversation(crate::chat::NativeContinuity::ReconnectOnly);
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.proof = Some(proof());
        source
    }

    fn listed(sessions: Vec<crate::chat::Session>) -> crate::terminal::ipc::ServerResponse {
        crate::terminal::ipc::ServerResponse::ChatListed { sessions }
    }

    /// Close reads only the agent rows, not the whole workspace model.
    fn read_agents() -> crate::terminal::ipc::ClientRequest {
        crate::terminal::ipc::ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Agents,
        }
    }

    fn model(agents: Vec<Agent>) -> crate::terminal::ipc::ServerResponse {
        crate::terminal::ipc::ServerResponse::WorkspaceMetadata(
            crate::workspace_model::metadata::Reply::Agents {
                identity: uuid::Uuid::nil(),
                agents,
            },
        )
    }

    /// Actual control framing checks the entire request sequence, including
    /// absence of replacement attach/close or ID-derived terminal cleanup.
    fn captured_close(
        source: &crate::chat::Session,
        steps: Vec<(
            crate::terminal::ipc::ClientRequest,
            crate::terminal::ipc::ServerResponse,
        )>,
    ) -> Result<(), String> {
        let (mut client, server) = scripted_daemon(source, steps);
        let result = close_captured_chat_with(&mut client, source);
        drop(client);
        server.join().unwrap();
        result
    }

    /// A daemon that answers exactly `steps`, in order, and fails on any
    /// request after them.
    fn scripted_daemon(
        source: &crate::chat::Session,
        steps: Vec<(
            crate::terminal::ipc::ClientRequest,
            crate::terminal::ipc::ServerResponse,
        )>,
    ) -> (crate::control::ControlClient, std::thread::JoinHandle<()>) {
        use crate::terminal::ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        };
        use std::os::unix::net::UnixStream;
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        peer.set_write_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let captured = source.clone();
        let server = std::thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            let mut respond = |request_id, response| {
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: proof(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            };
            respond(
                connect.request_id,
                ServerResponse::Connected {
                    proof: proof(),
                    resumed: Vec::new(),
                },
            );
            let mut terminal_inventory_read = false;
            for (expected, response) in steps {
                let request = loop {
                    let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                    assert_eq!(request.proof, Some(proof()));
                    // Ordinary Close asks for terminal inventory too. Permit
                    // that ordering so the old ID-substitution policy reaches
                    // the ownership assertion, not a fixture protocol mismatch.
                    if request.request == (ClientRequest::ListPage { after: None }) {
                        assert_eq!(expected, ClientRequest::ChatList);
                        assert!(
                            !terminal_inventory_read,
                            "terminal inventory may be read only once"
                        );
                        terminal_inventory_read = true;
                        write_frame(
                            &mut peer,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request.request_id),
                                proof: proof(),
                                message: ServerMessage::Response {
                                    response: ServerResponse::ListedPage {
                                        terminals: Vec::new(),
                                        complete: true,
                                    },
                                },
                            },
                        )
                        .unwrap();
                        continue;
                    }
                    break request;
                };
                assert_eq!(request.request, expected);
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            }
            if let Some(request) = read_frame::<ClientEnvelope>(&mut peer).unwrap() {
                if let ClientRequest::ChatAttach { session } = &request.request {
                    assert_eq!(
                        session, &captured,
                        "Fresh must never attach the replacement occupying the captured native ID"
                    );
                }
                panic!(
                    "unexpected cleanup after the captured source: {:?}",
                    request.request
                );
            }
        });
        (
            crate::control::ControlClient::from_stream(stream).unwrap(),
            server,
        )
    }

    /// #3095: giving up a conversation that failed to start must not retire
    /// the agent that runs as it, which the daemon's retained close does.
    #[test]
    fn giving_up_an_unhosted_conversation_keeps_the_agent_that_runs_as_it() {
        use crate::terminal::ipc::{ClientRequest, ServerResponse};
        let mut source = captured_source();
        source.launch.session_id = None;
        source.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "fixture".into(),
        };
        let close = |open_agents, steps| {
            let (client, server) = scripted_daemon(&source, steps);
            let result = close_sessions_through(
                client,
                std::path::Path::new("/nonexistent/daemon.sock"),
                &[CardKind::Chat(source.clone())],
                open_agents,
            );
            server.join().unwrap();
            result
        };
        let close_retained = || {
            (
                ClientRequest::ChatCloseRetained {
                    session: source.clone(),
                },
                ServerResponse::Accepted,
            )
        };
        // The agent keeps its conversation and whatever still holds it.
        close(
            OpenAgents::Spare,
            vec![
                (ClientRequest::ChatList, listed(vec![])),
                (read_agents(), model(vec![agent(&source)])),
            ],
        )
        .unwrap();
        // Without an agent, the retained owner is still closed.
        close(
            OpenAgents::Spare,
            vec![
                (ClientRequest::ChatList, listed(vec![])),
                (read_agents(), model(vec![])),
                close_retained(),
            ],
        )
        .unwrap();
        // Closing the conversation for good still retires its agent, as does
        // any other give-up, such as a card closed while it was reopening.
        for open_agents in [OpenAgents::Retire, OpenAgents::Keep] {
            close(
                open_agents,
                vec![(ClientRequest::ChatList, listed(vec![])), close_retained()],
            )
            .unwrap();
        }
    }

    pub(super) fn paired_source() -> crate::chat::Session {
        let mut source = captured_source();
        let host = proof();
        source.terminal = Some(Box::new(crate::model::TerminalSession {
            id: source.id,
            launch: source.launch.recipe.clone(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: host.host_session_id,
                boot_id: host.boot_id,
                host_incarnation: host.host_incarnation,
            },
        }));
        source
    }

    #[test]
    fn pane_close_without_a_daemon_only_settles_an_unretained_chat() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let mut source = captured_source();
        assert!(connect_for_chat_close(&socket, &source).unwrap().is_none());
        source.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "fixture".into(),
        };
        assert!(connect_for_chat_close(&socket, &source).is_err());
        source.native_continuity =
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        assert!(connect_for_chat_close(&socket, &source).is_err());
        assert!(connect_for_chat_close(&socket, &paired_source()).is_err());
    }

    #[test]
    fn fresh_close_requires_receipt_for_absent_retained_owner_or_pair() {
        use crate::terminal::ipc::{ClientRequest, ServerResponse};
        let mut retained = captured_source();
        retained.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "fixture".into(),
        };
        for source in [retained, paired_source()] {
            assert!(no_daemon_captured_close_result(&source).is_err());
            assert!(
                captured_close(
                    &source,
                    vec![
                        (ClientRequest::ChatList, listed(vec![])),
                        (read_agents(), model(vec![])),
                        (
                            ClientRequest::ChatCloseRetained {
                                session: source.clone()
                            },
                            ServerResponse::Accepted
                        ),
                    ]
                )
                .is_ok()
            );
            assert!(
                captured_close(
                    &source,
                    vec![
                        (ClientRequest::ChatList, listed(vec![])),
                        (read_agents(), model(vec![])),
                        (
                            ClientRequest::ChatCloseRetained {
                                session: source.clone()
                            },
                            ServerResponse::Detached
                        ),
                    ]
                )
                .is_err()
            );
        }
        assert!(no_daemon_captured_close_result(&captured_source()).is_ok());
    }

    #[test]
    fn fresh_close_refuses_same_id_replacement_before_attachment() {
        use crate::terminal::ipc::ClientRequest;
        let source = captured_source();
        for change in 0..5 {
            let mut replacement = source.clone();
            match change {
                0 => replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                1 => replacement.launch.recipe.arguments.push("--changed".into()),
                2 => {
                    replacement
                        .launch
                        .recipe
                        .environment
                        .insert("ACCOUNT".into(), "other".into());
                }
                3 => {
                    replacement.proof.as_mut().unwrap().host_incarnation =
                        crate::model::HostIncarnation::new("new-owner")
                }
                _ => {
                    replacement.native_continuity =
                        crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
                }
            }
            assert!(
                captured_close(
                    &source,
                    vec![(ClientRequest::ChatList, listed(vec![replacement]))]
                )
                .is_err(),
                "replacement variant {change}"
            );
        }
    }

    #[test]
    fn fresh_close_checks_attached_descriptor_before_close() {
        use crate::terminal::ipc::{ClientRequest, ServerResponse};
        let source = captured_source();
        let mut replacement = source.clone();
        replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(
            captured_close(
                &source,
                vec![
                    (ClientRequest::ChatList, listed(vec![source.clone()])),
                    (read_agents(), model(vec![])),
                    (
                        ClientRequest::ChatAttach {
                            session: source.clone()
                        },
                        ServerResponse::ChatAttached {
                            session: replacement,
                            snapshot: Default::default()
                        }
                    ),
                    (
                        ClientRequest::ChatDetach { chat_id: source.id },
                        ServerResponse::Detached
                    ),
                ]
            )
            .is_err()
        );
    }

    /// Closing an open agent's conversation retires the agent and removes its
    /// pane, so Fresh would start in a card that no longer exists. It refuses
    /// before closing anything, and again if an agent claims it mid-close.
    #[test]
    fn fresh_close_refuses_a_conversation_an_open_agent_runs_as() {
        use crate::terminal::ipc::{ClientRequest, ServerResponse};
        let source = captured_source();
        for live in [false, true] {
            assert_eq!(
                captured_close(
                    &source,
                    vec![
                        (
                            ClientRequest::ChatList,
                            listed(if live { vec![source.clone()] } else { vec![] })
                        ),
                        (read_agents(), model(vec![agent(&source)])),
                    ]
                ),
                Err(agent_owned_conversation())
            );
        }
        assert_eq!(
            captured_close(
                &source,
                vec![
                    (ClientRequest::ChatList, listed(vec![source.clone()])),
                    (read_agents(), model(vec![])),
                    (
                        ClientRequest::ChatAttach {
                            session: source.clone()
                        },
                        ServerResponse::ChatAttached {
                            session: source.clone(),
                            snapshot: Default::default()
                        }
                    ),
                    (
                        ClientRequest::ChatClose { chat_id: source.id },
                        ServerResponse::ChatClosed {
                            chat_id: source.id,
                            snapshot: Default::default()
                        }
                    ),
                    (read_agents(), model(vec![agent(&source)])),
                ]
            ),
            Err(agent_owned_conversation())
        );
    }

    #[test]
    fn fresh_close_never_follows_agent_replacement_before_or_after_close() {
        use crate::terminal::ipc::{ClientRequest, ServerResponse};
        let source = captured_source();
        let mut replacement = source.clone();
        replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        for live in [false, true] {
            assert!(
                captured_close(
                    &source,
                    vec![
                        (
                            ClientRequest::ChatList,
                            listed(if live { vec![source.clone()] } else { vec![] })
                        ),
                        (read_agents(), model(vec![agent(&replacement)])),
                    ]
                )
                .is_err()
            );
        }
        assert!(
            captured_close(
                &source,
                vec![
                    (ClientRequest::ChatList, listed(vec![source.clone()])),
                    (read_agents(), model(vec![])),
                    (
                        ClientRequest::ChatAttach {
                            session: source.clone()
                        },
                        ServerResponse::ChatAttached {
                            session: source.clone(),
                            snapshot: Default::default()
                        }
                    ),
                    (
                        ClientRequest::ChatClose { chat_id: source.id },
                        ServerResponse::ChatClosed {
                            chat_id: source.id,
                            snapshot: Default::default()
                        }
                    ),
                    (read_agents(), model(vec![agent(&replacement)])),
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn fresh_close_of_an_absent_unretained_conversation_asks_nothing_more() {
        use crate::terminal::ipc::ClientRequest;
        let source = captured_source();
        assert!(
            captured_close(
                &source,
                vec![
                    (ClientRequest::ChatList, listed(vec![])),
                    (read_agents(), model(vec![])),
                ]
            )
            .is_ok()
        );
    }

    /// A conversation a stopped daemon left without a live actor still runs
    /// as its open agent, so closing it retires that agent. One no agent runs
    /// as, and that nothing retained can own, asks the daemon nothing it
    /// could only refuse.
    #[test]
    fn a_conversation_an_open_agent_runs_as_is_closed_through_the_daemon() {
        for continuity in [
            crate::chat::NativeContinuity::ReconnectOnly,
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        ] {
            let session = conversation(continuity);
            assert!(!may_have_retained_owner(&session));
            let mut bound = agent(&session);
            assert!(bound_to_open_agent(&session, &[bound.clone()]));

            let other = conversation(crate::chat::NativeContinuity::ReconnectOnly);
            assert!(!bound_to_open_agent(&other, &[bound.clone()]));
            assert!(!bound_to_open_agent(&session, &[]));
            bound.closed = true;
            assert!(!bound_to_open_agent(&session, &[bound]));
        }
    }
}
