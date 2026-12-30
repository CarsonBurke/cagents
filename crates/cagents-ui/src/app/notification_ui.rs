//! Windows mirror attention and report focus; only the daemon delivers alerts.
mod device_desktop;

use super::update_resume::out_of_usage;
use super::*;
use crate::{
    automation_ui::RunRead,
    control::ControlClient,
    model::{DaemonRun, RunId},
    notifications::{Kind, Preferences, Presence, Side, Snapshot, Target, TestOutcome, Update},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, Weak},
    thread,
};

#[derive(Debug, Clone)]
pub enum Action {
    Snapshot(Snapshot),
    /// Whose windows the daemon says are in use, ahead of the notices that
    /// may have come since; see [`crate::terminal_ipc::named::AttendedSide`].
    Attended(Option<Side>),
    /// Someone pressed something in a window that was left in front.
    Used,
    /// What stopped chats left unfinished changed.
    Unfinished(crate::chat::unfinished::Reply),
    /// What waits for usage changed.
    LimitWaits(Vec<crate::terminal_ipc::named::LimitWaitView>),
    Activated(Target),
    /// The pending automation requests of this project changed, or of any
    /// project while the window was not watching.
    AutomationRequestsChanged(Option<std::path::PathBuf>),
    /// The daemon says automations, their runs or their receipts changed,
    /// or the window started watching for that.
    AutomationsChanged,
    /// The daemon says candidate records or daemon-refreshed Git, roster, or
    /// pull-request observations for them changed.
    CandidatesChanged,
    /// Automations might have changed while the window could not watch the
    /// daemon.
    AutomationsUnwatched,
    /// The saved commands changed, or the window started watching them.
    CommandsChanged,
    /// The commands agents asked to save changed.
    CommandRequestsChanged,
    HostBound(DaemonRun),
    /// The established notification watch disconnected before a fresh watch
    /// bound, so live panes owe one catch-up read on the next `HostBound`.
    HostDisconnected,
    SessionActivationExpired {
        session: TerminalId,
        generation: u64,
    },
    MergedWorktreeActivationExpired {
        worktree: PathBuf,
        generation: u64,
    },
    InboxResolved {
        lineage: crate::agent_execution::Lineage,
        operation: uuid::Uuid,
        result: Result<Box<TerminalSession>, ()>,
    },
    /// Which bot the run of an opened notice is of, if that could be read.
    RunBotFound {
        run: RunId,
        bot: Option<uuid::Uuid>,
        generation: u64,
        view: u64,
        focused: Option<CardId>,
    },
    ReviewsReported(Result<(), String>),
    /// Where the notices of this window's device appear, when that changes.
    DeviceNoticesAppear(device_desktop::Place),
    Test,
    Tested(Result<TestOutcome, String>),
    Failed(String),
}

fn run_not_opened() -> TransientNotice {
    TransientNotice::warning(
        Raised::Asked,
        "Close any open dialog and finish any open edit, then open this run from Run history under Bots.",
    )
}

/// Reads which bot `run` is of. What went wrong is for the page to say, which
/// reads the run itself.
fn find_run_bot(run: RunId) -> iced::Task<Option<uuid::Uuid>> {
    use super::automation_ui::{open_run_on_client, transport};
    let context = transport::Context::capture();
    iced::Task::future(async move {
        tokio::task::spawn_blocking(move || {
            let request = crate::automations::Request::ShowRun { run };
            match open_run_on_client(context, request, false, false) {
                Ok((crate::automations::Response::Detail(detail), ..)) => {
                    Some(detail.firing.automation)
                }
                _ => None,
            }
        })
        .await
        .ok()
        .flatten()
    })
}

fn lifecycle_backend() -> Option<(String, String, String)> {
    crate::device::selected().map(|device| {
        (
            device.name.clone(),
            device.host.clone(),
            device.executable.clone(),
        )
    })
}

// Publication can trail a receipt even after the reader leaves it. Keep a
// bounded working set of explicit reads for the notification watcher.
const MAX_VIEWED_RUN_RECEIPTS: usize = 128;

/// What unread journal news says about the agents the sidebar shows, and about
/// those it doesn't.
#[derive(Default)]
struct AttentionUpdates {
    /// The cards with news.
    unread: BTreeSet<CardId>,
    /// The notices that were read elsewhere since the last look.
    reads: Vec<uuid::Uuid>,
    /// The cards those leave without news.
    read: BTreeSet<CardId>,
    /// For each card whose news says a run failed or ended without an
    /// outcome, the worst it says.
    concerns: BTreeMap<CardId, crate::sidebar::UpdateConcern>,
    /// The notices of failed runs that no card shows, each with its run.
    background_failures: BTreeMap<uuid::Uuid, RunId>,
}

struct ViewedRun {
    run: RunRead,
    host: HostSessionProof,
}

impl ViewedRun {
    fn covers(&self, notice: &crate::notifications::Notice) -> bool {
        use crate::agent_execution::State as RunState;

        let evidence = &notice.event.evidence;
        if evidence.kind == Kind::Waiting {
            // The broker journals Waiting edges by revision. A later receipt
            // also covers a wait that the run has already moved past.
            return evidence
                .key
                .strip_prefix(&format!("{}:waiting:", self.run.id))
                .and_then(|revision| revision.parse::<u64>().ok())
                .is_some_and(|revision| {
                    revision > 0
                        && (revision < self.run.revision
                            || (revision == self.run.revision
                                && self.run.state == RunState::Waiting))
                });
        }
        // Terminal states are immutable. Their journal key is the run ID,
        // so only the exact outcome shown by the receipt can clear one.
        matches!(
            (self.run.state, evidence.kind),
            (RunState::Succeeded, Kind::Succeeded)
                | (RunState::Failed, Kind::Failed)
                | (RunState::Interrupted, Kind::Interrupted)
                | (RunState::Cancelled, Kind::Cancelled)
        ) && evidence.key == self.run.id.to_string()
    }
}

mod unfinished;
use unfinished::Unfinished;

struct ManagedActivation {
    agent: crate::agent_execution::Agent,
    display: crate::workspace_model::views::ManagedDisplay,
    session: crate::agent_execution::HostedSession,
}

impl ManagedActivation {
    /// The session the daemon knows this agent by, which a pane reading a
    /// finished run's transcript no longer names.
    fn owner(&self) -> &crate::agent_execution::HostedSession {
        use crate::agent_execution::HostedSession;
        match (&self.session, &self.agent.session) {
            (HostedSession::Chat(reader), Some(original))
                if crate::workspace_model::views::reads_finished_run(&self.agent, reader) =>
            {
                original
            }
            _ => &self.session,
        }
    }

    /// Whether `card` shows the very process this agent runs.
    fn runs_in(&self, card: &CardState) -> bool {
        use crate::agent_execution::HostedSession;
        let shown = match &card.kind {
            CardKind::Chat(session) => HostedSession::Chat(session.clone()),
            CardKind::Terminal(session) => HostedSession::Terminal(session.clone()),
            _ => return false,
        };
        self.session.same_process(&shown)
    }
}

#[derive(Default)]
struct Pending {
    presence: Option<Presence>,
    /// When someone came back to this window without its focus changing.
    used: Option<Instant>,
    preferences: Option<Preferences>,
    acknowledged: BTreeSet<uuid::Uuid>,
    /// Chats the person says left nothing to do, each with what they saw.
    settled: BTreeMap<TerminalId, crate::chat::unfinished::Seen>,
}

pub(super) struct Preview {
    pub notice: uuid::Uuid,
    pub rank: usize,
    /// The notice's title, then its body on the lines after it.
    pub text: String,
    seen: u64,
}

impl Preview {
    /// What it says to someone who already knows it is about `title`: a
    /// notice is usually titled as the chat it is from.
    pub(super) fn beyond(&self, title: &str) -> &str {
        match self.text.split_once('\n') {
            Some((about, body)) if about == crate::notifications::presentation::title(title) => {
                body
            }
            _ => &self.text,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct VisiblePane {
    card: CardId,
    session: Option<TerminalId>,
    can_acknowledge: bool,
}

pub(super) struct State {
    pub snapshot: Snapshot,
    /// Whose windows are in use, once another computer shows the notices.
    attended: Option<Side>,
    /// Derived once per broker snapshot, never searched during row rendering.
    pub previews: HashMap<TerminalId, Preview>,
    pub(super) unfinished: Unfinished,
    /// The chats off screen that could not start or send their message, and
    /// why.
    refused_starts: BTreeMap<CardId, crate::chat::unfinished::Fact>,
    preview_generation: u64,
    presence: Arc<Mutex<Presence>>,
    pending: Arc<Mutex<Pending>>,
    wake: Option<crossbeam_channel::Sender<()>>,
    receiver: async_channel::Receiver<Action>,
    /// The workspace the last published presence was derived from. Emptied to
    /// publish again without anyone having moved.
    last_workspace: Weak<WorkspaceState>,
    /// What the last published presence was derived from, past the durable
    /// workspace: the focused card, window focus, whether the card's pane is
    /// active, and which review a focused pull request pane has open.
    last_focus: Option<(Option<CardId>, bool, bool, Option<u64>)>,
    visible_pane: Option<VisiblePane>,
    visible_notices: BTreeSet<uuid::Uuid>,
    visible_acknowledged: bool,
    acknowledged: BTreeSet<uuid::Uuid>,
    /// The notices read here, those read elsewhere that already took the mark
    /// off their card, and those read before this window heard the journal.
    /// Each does so once at most: it says nothing of later news.
    applied_reads: BTreeSet<uuid::Uuid>,
    /// Whether this window heard what the journal holds.
    heard_journal: bool,
    /// See [`AttentionUpdates::background_failures`].
    background_failures: BTreeMap<uuid::Uuid, RunId>,
    /// What the newest notice nobody has looked at says, by the automation it
    /// is about.
    automation_notices: BTreeMap<uuid::Uuid, String>,
    shown_merged_worktrees: BTreeSet<uuid::Uuid>,
    /// Whether a test notification is waiting on the desktop's answer.
    pub testing: bool,
    /// In a device window, how its notices reach this computer's desktop.
    device_desktop: Option<device_desktop::DeviceDesktop>,
    pending_run_read: Option<(CardId, ViewedRun)>,
    viewed_runs: indexmap::IndexMap<RunId, ViewedRun>,
    host: Option<DaemonRun>,
    // HostBound precedes its Snapshot on the one observer FIFO. Retained old
    // snapshots may still inform existing chrome, but cannot authorize a click.
    snapshot_host: Option<HostSessionProof>,
    snapshot_backend: Option<(String, String, String)>,
    inbox_activation: Option<(crate::agent_execution::Lineage, uuid::Uuid)>,
    session_activation: Option<TerminalId>,
    merged_worktree_activation: Option<(crate::notifications::MergedWorktree, u64)>,
    pub(super) activation_generation: u64,
    activation_attempt: Option<(Weak<WorkspaceState>, bool, uuid::Uuid, u64)>,
    #[cfg(test)]
    activation_attempts: usize,
}

impl State {
    pub(super) fn has_bound_host(&self) -> bool {
        self.host.is_some()
    }

    pub(super) fn bound_host(&self) -> Option<&DaemonRun> {
        self.host.as_ref()
    }

    /// What there is to say of `automation` that nobody has looked at.
    pub(super) fn automation_notice(&self, automation: uuid::Uuid) -> Option<&String> {
        self.automation_notices.get(&automation)
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            snapshot: Snapshot::default(),
            attended: None,
            previews: HashMap::new(),
            unfinished: Unfinished::default(),
            refused_starts: BTreeMap::new(),
            preview_generation: 0,
            presence: Arc::new(Mutex::new(Presence::default())),
            pending: Arc::new(Mutex::new(Pending::default())),
            wake: None,
            receiver: async_channel::bounded(32).1,
            last_workspace: Weak::new(),
            last_focus: None,
            visible_pane: None,
            visible_notices: BTreeSet::new(),
            visible_acknowledged: false,
            acknowledged: BTreeSet::new(),
            applied_reads: BTreeSet::new(),
            heard_journal: false,
            background_failures: BTreeMap::new(),
            automation_notices: BTreeMap::new(),
            shown_merged_worktrees: BTreeSet::new(),
            testing: false,
            device_desktop: None,
            pending_run_read: None,
            viewed_runs: Default::default(),
            host: None,
            snapshot_host: None,
            snapshot_backend: None,
            inbox_activation: None,
            session_activation: None,
            merged_worktree_activation: None,
            activation_generation: 0,
            activation_attempt: None,
            #[cfg(test)]
            activation_attempts: 0,
        }
    }
}

impl State {
    pub(super) fn scope_changed(&mut self) {
        self.activation_attempt = None;
    }

    fn changed(&self, change: impl FnOnce(&mut Pending)) {
        change(&mut self.pending.lock().unwrap_or_else(|p| p.into_inner()));
        self.deliver_pending();
    }

    /// Has what is pending sent now rather than when its retry is due.
    fn deliver_pending(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }

    pub(super) fn is_acknowledged(&self, id: uuid::Uuid) -> bool {
        self.acknowledged.contains(&id)
    }

    /// Tells the daemon whose desktop these settings are for: this computer's,
    /// even in a window that works with a device.
    pub fn preferences(&self, preferences: Preferences) {
        match &self.device_desktop {
            Some(desktop) => desktop.preferences(preferences),
            None => self.changed(|pending| pending.preferences = Some(preferences)),
        }
    }

    /// Where a device's notices appear, for a window that works with one.
    pub(super) fn device_explanation(&self) -> Option<String> {
        let desktop = self.device_desktop.as_ref()?;
        let device = crate::device::selected()?;
        Some(device_desktop::explanation(
            &device.name,
            desktop.place.as_ref(),
        ))
    }

    /// Preferences queued for the daemon and not yet sent.
    #[cfg(test)]
    pub(super) fn pending_preferences(&self) -> Option<Preferences> {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .preferences
    }

    /// Presence queued for the daemon and not yet sent, taken as if sent.
    #[cfg(test)]
    pub(super) fn take_pending_presence_for_test(&self) -> Option<Presence> {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .presence
            .take()
    }

    #[cfg(test)]
    pub(super) fn focused_session_for_test(&self) -> Option<TerminalId> {
        self.presence
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .focused
    }

    /// Records an activation attempt in progress, as a blocked activation
    /// leaves one.
    #[cfg(test)]
    pub(super) fn attempt_activation_for_test(&mut self, workspace: &Arc<WorkspaceState>) {
        self.activation_attempt = Some((Arc::downgrade(workspace), true, uuid::Uuid::nil(), 0));
    }

    #[cfg(test)]
    pub(super) fn activation_attempted_for_test(&self) -> bool {
        self.activation_attempt.is_some()
    }

    #[cfg(test)]
    pub(super) fn acknowledged_for_test(&self, id: uuid::Uuid) -> bool {
        self.acknowledged.contains(&id)
    }

    /// Whether a chat still waits to be brought forward.
    #[cfg(test)]
    pub(super) fn awaits_session(&self) -> bool {
        self.session_activation.is_some()
    }

    pub(super) fn acknowledge(&mut self, id: uuid::Uuid) {
        self.applied_reads.insert(id);
        if self.acknowledged.insert(id) {
            // Explicit local reads must retire their excerpt immediately,
            // including while the broker acknowledgement is disconnected.
            self.previews.retain(|_, preview| preview.notice != id);
            self.changed(|pending| {
                pending.acknowledged.insert(id);
            });
        }
    }
}

/// What to tell the reader when the daemon refuses a presence, if anything. A
/// pane stays open while its terminal closes, and the presence every window
/// publishes names each open pane, so the daemon refuses it until that terminal
/// has gone. The retry publishes it again, and there's nothing for anyone to do.
fn presence_refusal_notice(error: &crate::control::ControlError) -> Option<String> {
    let settles_on_retry = matches!(
        error,
        crate::control::ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
            retryable: true,
            ..
        }
    );
    if settles_on_retry {
        tracing::debug!(%error, "presence refused for now; publishing it again");
    }
    (!settles_on_retry).then(|| error.to_string())
}

fn connect() -> Result<ControlClient, String> {
    let socket = crate::terminal_ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    ControlClient::connect(&socket).map_err(|error| error.to_string())
}

/// This computer's own daemon, whichever computer the window works with.
pub(super) fn connect_here() -> Result<ControlClient, String> {
    let socket =
        crate::terminal_ipc::local_daemon_socket_path().map_err(|error| error.to_string())?;
    ControlClient::connect(&socket).map_err(|error| error.to_string())
}

/// Resolve only the current, unambiguous live terminal owner. This is a
/// directory/descriptor read on an existing daemon, never an inbox read.
fn resolve_inbox(lineage: crate::agent_execution::Lineage) -> Result<TerminalSession, ()> {
    use crate::agent_execution::{
        Authority, Operation, Reply,
        directory::{Scope, Surface},
    };
    let mut client = connect().map_err(|_| ())?;
    let Reply::Directory(directory) = client
        .agent(Authority::default(), Operation::Directory(Scope::All))
        .map_err(|_| ())?
    else {
        return Err(());
    };
    let mut owners = directory
        .caller
        .iter()
        .chain(&directory.sessions)
        .filter(|entry| entry.lineage == lineage);
    let owner = owners.next().ok_or(())?;
    if owners.next().is_some() || owner.surface != Surface::Terminal || owner.provider.is_none() {
        return Err(());
    }
    let session = client
        .list()
        .map_err(|_| ())?
        .into_iter()
        .find(|descriptor| descriptor.session.id == owner.id)
        .ok_or(())?
        .session;
    session.continuity.live_proof().ok_or(())?;
    Ok(session)
}

fn same_live_terminal(current: &TerminalSession, fresh: &TerminalSession) -> bool {
    current.id == fresh.id
        && current.launch == fresh.launch
        && fresh.continuity.live_proof().is_some()
        && current.continuity.live_proof() == fresh.continuity.live_proof()
}

/// Tells the window whose windows are in use. Asked after a snapshot is read
/// and told before it, so it is never older than the notices.
fn observe_attended(
    client: &mut ControlClient,
    sender: &async_channel::Sender<Action>,
) -> Result<(), String> {
    let side = match client.attended_side(None) {
        Ok(side) => side,
        Err(error @ crate::control::ControlError::Remote { .. }) => {
            tracing::debug!(%error, "the background service did not say whose windows are in use");
            None
        }
        Err(error) => return Err(error.to_string()),
    };
    sender
        .send_blocking(Action::Attended(side))
        .map_err(|error| error.to_string())
}

fn observe(
    sender: &async_channel::Sender<Action>,
    presence: &Mutex<Presence>,
    bound: &mut bool,
    unfinished: &mut crate::chat::unfinished::Reply,
    waits: &mut Vec<crate::terminal_ipc::named::LimitWaitView>,
) -> Result<(), String> {
    let mut client = connect()?;
    let run = client.run().clone();
    let presence = presence.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let snapshot = client
        .watch_notifications(presence)
        .map_err(|error| error.to_string())?;
    sender
        .send_blocking(Action::HostBound(run))
        .map_err(|error| error.to_string())?;
    *bound = true;
    observe_attended(&mut client, sender)?;
    sender
        .send_blocking(Action::Snapshot(snapshot))
        .map_err(|error| error.to_string())?;
    unfinished::observe(&mut client, sender, unfinished)?;
    out_of_usage::observe(&mut client, sender, waits)?;
    // Changes made before watching were not pushed to this window.
    // AutomationRequestsChanged(None) reads both automation and command proposals.
    for action in [
        Action::AutomationRequestsChanged(None),
        Action::AutomationsChanged,
        Action::CommandsChanged,
    ] {
        sender
            .send_blocking(action)
            .map_err(|error| error.to_string())?;
    }
    while !sender.is_closed() {
        let action = match client
            .next_notification()
            .map_err(|error| error.to_string())?
        {
            Update::Changed => {
                let snapshot = client
                    .read_notifications()
                    .map_err(|error| error.to_string())?;
                observe_attended(&mut client, sender)?;
                unfinished::observe(&mut client, sender, unfinished)?;
                out_of_usage::observe(&mut client, sender, waits)?;
                Action::Snapshot(snapshot)
            }
            Update::Activated(session) => Action::Activated(session),
            Update::AutomationProposalsChanged(repository) => {
                Action::AutomationRequestsChanged(Some(repository))
            }
            Update::AutomationsChanged => Action::AutomationsChanged,
            Update::CandidatesChanged => Action::CandidatesChanged,
            Update::CommandsChanged => Action::CommandsChanged,
            Update::CommandProposalsChanged => Action::CommandRequestsChanged,
            // Browser runs that need consent are not offered in windows yet.
            Update::CommandRunConfirmation(_) => continue,
        };
        sender
            .send_blocking(action)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Delivers this window's presence, preferences and acknowledgements each
/// time `wake` says some are pending, until the window goes.
///
/// One connection is kept between wakes. Presence is republished on every
/// workspace change and focus move, so connecting and handshaking for each
/// would put a round trip through the daemon's accept path behind every
/// pane switch. The kept connection is used only while it is quiet: a daemon
/// that exits tells it so and one that crashes closes it, so a quiet one
/// never reaches a replaced daemon.
fn deliver_control(
    wake: &crossbeam_channel::Receiver<()>,
    pending: &Mutex<Pending>,
    sender: &async_channel::Sender<Action>,
    mut connect: impl FnMut() -> Result<ControlClient, String>,
) {
    let mut kept: Option<ControlClient> = None;
    'control: while wake.recv().is_ok() {
        let mut last_error = None;
        loop {
            if sender.is_closed() {
                break 'control;
            }
            let requests = std::mem::take(&mut *pending.lock().unwrap_or_else(|p| p.into_inner()));
            let result = match kept.take().filter(ControlClient::is_quiet) {
                Some(mut client) => match deliver(&mut client, &requests) {
                    Ok(()) => Ok(client),
                    // The daemon can go between the quiet check and the
                    // request. Every command is idempotent, so they are sent
                    // again on a new connection before anything is reported.
                    Err(Undelivered {
                        connection: Connection::Lost,
                        ..
                    }) => {
                        tracing::debug!("kept notification connection lost; reconnecting");
                        deliver_connected(&mut connect, &requests)
                    }
                    Err(undelivered) => Err((undelivered, Some(Box::new(client)))),
                },
                None => deliver_connected(&mut connect, &requests),
            };
            let undelivered = match result {
                Ok(client) => {
                    kept = Some(client);
                    break;
                }
                Err((undelivered, client)) => {
                    kept = client
                        .filter(|_| undelivered.connection == Connection::Answered)
                        .map(|client| *client);
                    undelivered
                }
            };
            // Retain the commands across a daemon restart, but let a newer
            // focus/settings update win.
            let mut newer = pending.lock().unwrap_or_else(|p| p.into_inner());
            newer.presence = newer.presence.take().or(requests.presence);
            newer.used = newer.used.or(requests.used);
            newer.preferences = newer.preferences.or(requests.preferences);
            newer.acknowledged.extend(requests.acknowledged);
            for (chat, seen) in requests.settled {
                newer.settled.entry(chat).or_insert(seen);
            }
            drop(newer);
            if let Some(error) = undelivered.notice
                && last_error.as_ref() != Some(&error)
            {
                last_error = Some(error.clone());
                let _ = sender.send_blocking(Action::Failed(error));
            }
            if let Err(crossbeam_channel::RecvTimeoutError::Disconnected) =
                wake.recv_timeout(crate::daemon_health::retry_delay())
            {
                break 'control;
            }
        }
    }
}

/// Commands the daemon did not take, and what that says of the connection
/// they were sent on.
struct Undelivered {
    /// What the window reports, unless sending them again settles it.
    notice: Option<String>,
    connection: Connection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Connection {
    /// The daemon answered on it, so it can be kept.
    Answered,
    /// A request or its answer ran out of time. A late answer can't be
    /// read in order, and a write cut short may have left part of a frame
    /// on the stream, so it is not kept, but nothing shows the daemon gone.
    Unanswered,
    /// It failed as a connection does: the daemon may be gone or replaced.
    Lost,
}

impl Undelivered {
    fn of(error: &crate::control::ControlError, notice: Option<String>) -> Self {
        use crate::control::ControlError;
        let connection = match error {
            ControlError::Remote { .. } => Connection::Answered,
            // A reply, or a write the daemon is not reading, that ran out
            // of time.
            error if crate::control::is_timeout_error(error) => Connection::Unanswered,
            _ => Connection::Lost,
        };
        Self { notice, connection }
    }
}

/// [`deliver`] over a new connection, which is returned to be kept. A failed
/// delivery returns the connection where it can still be kept, boxed so the
/// error stays small.
fn deliver_connected(
    connect: &mut impl FnMut() -> Result<ControlClient, String>,
    requests: &Pending,
) -> Result<ControlClient, (Undelivered, Option<Box<ControlClient>>)> {
    let mut client = connect().map_err(|error| {
        let undelivered = Undelivered {
            notice: Some(error),
            connection: Connection::Lost,
        };
        (undelivered, None)
    })?;
    match deliver(&mut client, requests) {
        Ok(()) => Ok(client),
        Err(undelivered) => Err((undelivered, Some(Box::new(client)))),
    }
}

/// Sends `requests` over `client`. A refusal that settles on its own when
/// sent again fails without a notice.
fn deliver(client: &mut ControlClient, requests: &Pending) -> Result<(), Undelivered> {
    if let Some(presence) = requests.presence.clone() {
        client
            .notification_presence(presence)
            .map_err(|error| Undelivered::of(&error, presence_refusal_notice(&error)))?;
    }
    if let Some(at) = requests.used {
        match client.attended_side(Some((instance::window_slot(), at))) {
            Ok(_) => {}
            Err(error @ crate::control::ControlError::Remote { .. }) => {
                tracing::debug!(%error, "the background service did not note that the window is in use");
            }
            Err(error) => return Err(Undelivered::of(&error, None)),
        }
    }
    if requests.preferences.is_some() {
        client
            .notification_preferences(requests.preferences)
            .map_err(|error| Undelivered::of(&error, Some(error.to_string())))?;
    }
    for id in &requests.acknowledged {
        client
            .acknowledge_notification(*id)
            .map_err(|error| Undelivered::of(&error, Some(error.to_string())))?;
    }
    if !requests.settled.is_empty() {
        client
            .settle_chats(requests.settled.values().cloned().collect())
            .map_err(|error| Undelivered::of(&error, Some(error.to_string())))?;
    }
    Ok(())
}

impl Cagents {
    pub(super) fn start_notifications(&mut self) {
        self.sync_notification_presence();
        let (sender, receiver) = async_channel::bounded(32);
        self.notification_ui.receiver = receiver;
        let presence = self.notification_ui.presence.clone();
        let observer = sender.clone();
        let _ = thread::Builder::new()
            .name("cagents-attention".into())
            .spawn(move || {
                // Outlives a lost connection, as what the window shows does.
                let mut unfinished = crate::chat::unfinished::Reply::default();
                let mut waits = Vec::new();
                while !observer.is_closed() {
                    let mut bound = false;
                    if let Err(error) = observe(
                        &observer,
                        &presence,
                        &mut bound,
                        &mut unfinished,
                        &mut waits,
                    ) {
                        tracing::debug!(%error, "notification observation disconnected");
                        if bound {
                            let _ = observer.send_blocking(Action::HostDisconnected);
                        }
                        // Unwatched, a change goes untold: each attempt to
                        // watch again stands in for what it would have said.
                        let _ = observer.try_send(Action::AutomationRequestsChanged(None));
                        let _ = observer.try_send(Action::AutomationsUnwatched);
                    }
                    crate::daemon_health::wait_to_retry(|| observer.is_closed());
                }
            });
        if let Some(device) = crate::device::selected() {
            self.notification_ui.device_desktop = Some(device_desktop::DeviceDesktop::start(
                device.name.clone(),
                sender.clone(),
            ));
            self.report_device_desktop_focus();
        }
        let (wake, receiver) = crossbeam_channel::bounded(1);
        self.notification_ui.wake = Some(wake);
        let pending = self.notification_ui.pending.clone();
        let _ = thread::Builder::new()
            .name("cagents-notification-control".into())
            .spawn(move || deliver_control(&receiver, &pending, &sender, connect));
        self.notification_ui
            .preferences(self.settings.notifications);
    }

    fn report_device_desktop_focus(&self) {
        if let Some(desktop) = &self.notification_ui.device_desktop {
            desktop.focused(self.refresh_ui.focused);
        }
    }

    /// Opens what a clicked notice of this window's device is about. The
    /// device's own list says what that is, so the click carries nothing
    /// else.
    pub(super) fn open_device_notice(
        &mut self,
        notice: uuid::Uuid,
        token: Option<String>,
    ) -> Task<Message> {
        let target = self
            .notification_ui
            .snapshot
            .notices
            .iter()
            .find(|current| current.id == notice)
            .map(|notice| notice.event.target.clone());
        let raise = self.activate_main_window(token);
        let Some(target) = target else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "That notification was already read or replaced.",
            ));
            return raise;
        };
        Task::batch([self.open_clicked_notice(target), raise])
    }

    /// Opens what a clicked desktop notification is about. A menu or the
    /// message box makes way, and the box keeps its text. Behind a dialog, the
    /// command palette or a rename it waits, and says so: the click was made
    /// outside the window, where nothing shows what is in the way.
    pub(super) fn open_clicked_notice(&mut self, target: Target) -> Task<Message> {
        // The click only brings the window forward.
        if matches!(target, Target::PullRequest(_)) {
            return self.update_notifications(Action::Activated(target));
        }
        let covered =
            self.modal_is_open() || self.palette.is_open() || self.chrome_ui.is_renaming();
        let held = covered
            || self.window_exit.exit.is_some()
            || self.window_exit.update_prepared
            || self.focused_repository_is_saving();
        if held {
            let updating = self.window_exit.update_prepared;
            let reason = match &target {
                Target::Session(_) if updating => {
                    Some("An update is being prepared. This opens if the update doesn't go ahead.")
                }
                Target::Session(_) if covered => {
                    Some("Finish what is open in this window, and what you clicked opens.")
                }
                // It waits only a moment: see `MergedWorktreeActivationExpired`.
                Target::MergedWorktree(_) if updating => Some(
                    "An update is being prepared. If it doesn't go ahead and this merged worktree doesn't open, find it in Projects.",
                ),
                Target::MergedWorktree(_) if covered => Some(
                    "Finish what is open in this window. If this merged worktree doesn't open then, find it in Projects.",
                ),
                // The others answer for themselves.
                _ => None,
            };
            let opened = self.update_notifications(Action::Activated(target));
            if let Some(reason) = reason {
                self.status = Some(TransientNotice::warning(Raised::Asked, reason));
            }
            return opened;
        }
        if self.chrome_ui.is_open() {
            self.chrome_ui.close();
        }
        self.leave_quick_chat_for(|app| app.update_notifications(Action::Activated(target)))
    }

    pub(super) fn acknowledge_card_notices(&mut self, card: CardId) {
        let session = self.card_state(card).and_then(card_session);
        let ids: Vec<_> = self
            .notification_ui
            .snapshot
            .notices
            .iter()
            .filter(|notice| session.is_some() && notice.event.source_session() == session)
            .map(|notice| notice.id)
            .collect();
        for id in ids {
            self.notification_ui.acknowledge(id);
        }
    }

    pub(super) fn defer_run_attention(
        &mut self,
        card: CardId,
        run: RunRead,
        host: HostSessionProof,
    ) {
        self.notification_ui.pending_run_read = host
            .is_complete()
            .then_some((card, ViewedRun { run, host }));
    }

    fn sync_visible_run_attention(&mut self) {
        let Some((card, read)) = self.notification_ui.pending_run_read.as_ref() else {
            return;
        };
        if !self.automation_ui.shows_run_read(read.run)
            || !self
                .card_state(*card)
                .is_some_and(|state| state.existence.is_open())
        {
            self.notification_ui.pending_run_read = None;
            return;
        }
        if !self.pane_is_active(*card)
            || self.automation_ui.shows_commands()
            || !self.workspace.is_in_viewport(*card)
        {
            return;
        }

        let (_, read) = self
            .notification_ui
            .pending_run_read
            .take()
            .expect("checked above");
        let run = read.run.id;
        let viewed = &mut self.notification_ui.viewed_runs;
        viewed.shift_remove(&run);
        if viewed.len() == MAX_VIEWED_RUN_RECEIPTS {
            viewed.shift_remove_index(0);
        }
        viewed.insert(run, read);
        self.sync_read_run_attention();
    }

    fn sync_read_run_attention(&mut self) {
        let state = &self.notification_ui;
        if state.viewed_runs.is_empty()
            || state.snapshot_host.is_none()
            || self.notification_ui.snapshot_backend != lifecycle_backend()
        {
            return;
        }
        let ids: Vec<_> = state
            .snapshot
            .notices
            .iter()
            .filter(|notice| {
                let Target::AgentRun(run) = notice.event.target else {
                    return false;
                };
                !notice.acknowledged
                    && !state.acknowledged.contains(&notice.id)
                    && state.viewed_runs.get(&run).is_some_and(|read| {
                        Some(&read.host) == state.snapshot_host.as_ref() && read.covers(notice)
                    })
            })
            .map(|notice| notice.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        for id in ids {
            self.notification_ui.acknowledge(id);
        }
        self.refresh_automation_attention();
    }

    /// Counts on Automations what nobody has looked at and no channel or pane
    /// row can show: the automations the system paused until the user acts,
    /// that wait for a sign-in or that skipped a scheduled run, each once
    /// however often it happened, and the runs that failed. The sidebar marks
    /// the row of each of the former and says there what it is. The daemon
    /// retires the first once the automation is edited, enabled or removed,
    /// and opening the automation acknowledges them; see
    /// [`Self::acknowledge_automation_pauses`]. It retires a failed run once a
    /// later one of the same work ends, and seeing the run listed or opening
    /// it acknowledges it; see [`Self::acknowledge_listed_failures`].
    fn refresh_automation_attention(&mut self) {
        let state = &self.notification_ui;
        let mut unseen = BTreeMap::new();
        for notice in &state.snapshot.notices {
            if let Target::Automation { id, .. } = notice.event.target
                && !notice.acknowledged
                && !state.acknowledged.contains(&notice.id)
            {
                // The newest comes first.
                unseen.entry(id).or_insert_with(|| {
                    crate::notifications::presentation::message(&notice.event, true).body
                });
            }
        }
        let failed = state
            .background_failures
            .keys()
            .filter(|notice| !state.acknowledged.contains(*notice))
            .count();
        self.sidebar_state
            .set_automation_attention(unseen.len() + failed);
        if self.notification_ui.automation_notices != unseen {
            self.notification_ui.automation_notices = unseen;
            self.sync_sidebar_bots();
        }
    }

    /// Mirrors unread daemon merged-worktree alerts into the in-app Notices
    /// tray, and withdraws any whose daemon notice has since been retired.
    fn sync_merged_worktree_notices(&mut self) {
        let mut live_keys = BTreeSet::new();
        let mut incoming = Vec::new();
        for notice in &self.notification_ui.snapshot.notices {
            let Target::MergedWorktree(mw) = &notice.event.target else {
                continue;
            };
            let worktree_id = crate::repository::stable_worktree_id(&mw.worktree);
            live_keys.insert(worktree_id);
            if notice.acknowledged
                || self.notification_ui.acknowledged.contains(&notice.id)
                || self
                    .notification_ui
                    .shown_merged_worktrees
                    .contains(&notice.id)
            {
                continue;
            }
            let message = match notice
                .event
                .content
                .as_ref()
                .map(|content| content.preview.trim())
                .filter(|preview| !preview.is_empty())
            {
                Some(preview) => format!("{} (#{}) is merged. {preview}.", mw.branch, mw.number),
                None => format!(
                    "{} (#{}) is merged. {}",
                    mw.branch,
                    mw.number,
                    mw.reason.in_app_summary()
                ),
            };
            let mut transient = TransientNotice::warning(Raised::Background, message)
                .with_key(NoticeKey::MergedWorktree(worktree_id));
            transient.daemon_notice_id = Some(notice.id);
            incoming.push((notice.id, transient));
        }
        let stale: Vec<crate::model::WorktreeId> = self
            .notices
            .recent()
            .filter_map(|entry| match entry.notice.key {
                Some(NoticeKey::MergedWorktree(id))
                    if entry.notice.daemon_notice_id.is_some() && !live_keys.contains(&id) =>
                {
                    Some(id)
                }
                _ => None,
            })
            .collect();
        for id in stale {
            self.notices.resolve(NoticeKey::MergedWorktree(id));
        }
        self.notification_ui.shown_merged_worktrees.retain(|id| {
            self.notification_ui
                .snapshot
                .notices
                .iter()
                .any(|notice| notice.id == *id)
        });
        for (id, transient) in incoming {
            self.notification_ui.shown_merged_worktrees.insert(id);
            self.report_notice(transient);
        }
    }

    /// What a notice nobody has looked at says of a scheduled run of the bot
    /// called `name` that never began, in one line; its page has the reason.
    pub(super) fn missed_run_line(&self, automation: uuid::Uuid, name: &str) -> Option<String> {
        let state = &self.notification_ui;
        let notice = state.snapshot.notices.iter().find(|notice| {
            matches!(notice.event.target, Target::Automation { id, .. } if id == automation)
                && notice.event.evidence.kind == crate::notifications::Kind::Failed
                && !notice.acknowledged
                && !state.acknowledged.contains(&notice.id)
        })?;
        let failed = notice
            .event
            .evidence
            .key
            .ends_with(crate::notifications::FAILED_RUN);
        Some(if failed {
            format!("A scheduled run of {name} failed before it began.")
        } else {
            format!("A scheduled run of {name} was skipped.")
        })
    }

    /// The user opened `automation`, where its paused status and the
    /// control to enable it are shown, or went to it from the sidebar, whose
    /// row says what holds it up, so its pauses are seen: they stop
    /// counting, here and in every window, whether or not the user then
    /// enables it. Someone who leaves it paused on purpose has nothing left
    /// to clear.
    pub(super) fn acknowledge_automation_pauses(&mut self, automation: uuid::Uuid) {
        let ids: Vec<_> = self
            .notification_ui
            .snapshot
            .notices
            .iter()
            .filter(|notice| {
                !notice.acknowledged
                    && matches!(notice.event.target, Target::Automation { id, .. } if id == automation)
            })
            .map(|notice| notice.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        for id in ids {
            self.notification_ui.acknowledge(id);
        }
        self.refresh_automation_attention();
    }

    /// Seeing `runs` listed with how each ended is seeing those that failed,
    /// where no pane shows them.
    pub(super) fn acknowledge_listed_failures(&mut self, runs: &[RunId]) {
        let ids: Vec<_> = self
            .notification_ui
            .background_failures
            .iter()
            .filter(|(notice, run)| {
                runs.contains(run) && !self.notification_ui.acknowledged.contains(*notice)
            })
            .map(|(notice, _)| *notice)
            .collect();
        if ids.is_empty() {
            return;
        }
        for id in ids {
            self.notification_ui.acknowledge(id);
        }
        self.refresh_automation_attention();
    }

    fn visible_attention_owner(&self) -> Option<VisiblePane> {
        self.workspace
            .focused()
            .filter(|card| self.pane_is_active(*card))
            .map(|card| VisiblePane {
                card,
                session: self.card_state(card).and_then(card_session),
                can_acknowledge: match self.cards.get(&card) {
                    Some(CardRuntime::Chat(runtime)) => {
                        runtime.handle().is_some_and(|handle| handle.is_connected())
                    }
                    Some(CardRuntime::Terminal(handle)) => handle.has_current_attachment(),
                    _ => false,
                },
            })
    }

    pub(super) fn sync_visible_attention(&mut self) -> Task<Message> {
        self.sync_visible_run_attention();
        let visible = self.visible_attention_owner();
        if self.notification_ui.visible_pane == visible {
            return Task::none();
        }
        self.notification_ui.visible_pane = visible;
        self.notification_ui.visible_acknowledged = false;
        let session = visible.and_then(|pane| pane.session);
        self.notification_ui.visible_notices = self
            .notification_ui
            .snapshot
            .notices
            .iter()
            .filter(|notice| {
                session.is_some()
                    && notice.event.source_session() == session
                    && !notice.acknowledged
                    && !self.notification_ui.acknowledged.contains(&notice.id)
            })
            .map(|notice| notice.id)
            .collect();
        self.attention_focus_epoch = self.attention_focus_epoch.wrapping_add(1);
        let epoch = self.attention_focus_epoch;
        visible.map_or_else(Task::none, |pane| {
            cosmic::task::future(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                Message::AcknowledgeVisiblePane {
                    card: pane.card,
                    epoch,
                }
            })
        })
    }

    /// Whether [`Self::acknowledge_visible_pane`] would only record that the
    /// visible pane's dwell ended: the pane is still the one the dwell began
    /// on, no notice from then is unread and its card has no unread update.
    pub(super) fn visible_dwell_reads_nothing(&self) -> bool {
        let visible = self.visible_attention_owner();
        visible.is_some_and(|pane| {
            self.notification_ui.visible_pane == visible
                && self.notification_ui.visible_notices.is_empty()
                && !self.sidebar_state.has_card_update(pane.card)
        })
    }

    pub(super) fn acknowledge_visible_pane(&mut self) -> Task<Message> {
        // A conversation can be replaced inside the same focused card. Check
        // its owner again before consuming a timer's captured journal IDs,
        // including when replacement precedes the next update-tail sync.
        let visible = self.visible_attention_owner();
        if visible.is_none() || self.notification_ui.visible_pane != visible {
            return self.sync_visible_attention();
        }
        if self.left_in_front() {
            return Task::none();
        }
        // The timer owns the notices present at its visibility boundary. A
        // newer opted-in alert must survive an older parent's pending dwell.
        self.notification_ui.visible_acknowledged = true;
        let ids = std::mem::take(&mut self.notification_ui.visible_notices);
        for id in ids {
            self.notification_ui.acknowledge(id);
        }
        if let Some(pane) = visible
            && pane.can_acknowledge
            && let Some(CardRuntime::Terminal(handle)) = self.cards.get(&pane.card)
        {
            let _ = handle.acknowledge_conversation_attention();
        }
        if let Some(pane) = visible
            && !self.sidebar_state.has_card_update(pane.card)
            && pane.session.is_some()
            && pane.can_acknowledge
        {
            if let Some(CardRuntime::Terminal(handle)) = self.cards.get(&pane.card) {
                let _ = handle.acknowledge_updates();
            }
            return self.acknowledge_visible_chat_lineage(pane.card);
        }
        self.acknowledge_active_pane_with_notices(false)
    }

    /// Whether someone works from another computer, so isn't reading what is
    /// left in front here. It waits until this window is used again.
    pub(super) fn left_in_front(&self) -> bool {
        self.notification_ui
            .attended
            .is_some_and(|side| side != Side::of_window(instance::window_slot()))
    }

    pub(super) fn sync_notification_presence(&mut self) {
        let focused_card = self.workspace.focused();
        let qualified = focused_card.is_some_and(|card| self.pane_is_active(card));
        // A pane can open another review without the durable workspace
        // changing, and the review it shows names the alert it focuses.
        let review = focused_card.and_then(|card| match self.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) if pane.branch.is_none() => {
                Some(pane.review.selection_generation())
            }
            _ => None,
        });
        let focus = (focused_card, self.refresh_ui.focused, qualified, review);
        if self.notification_ui.last_focus == Some(focus)
            && self.notification_ui.last_workspace.as_ptr() == Arc::as_ptr(&self.durable)
        {
            return;
        }
        let used = self
            .notification_ui
            .last_focus
            .is_some_and(|(card, focused, _, review)| {
                (card, focused, review) != (focus.0, focus.1, focus.3)
            });
        if used && focus.1 && self.notification_ui.attended.is_some() {
            // Someone moved here just now. The daemon hears of it from the
            // presence below, and says so in turn.
            self.notification_ui.attended = Some(Side::of_window(instance::window_slot()));
        }
        self.notification_ui.last_focus = Some(focus);
        self.report_device_desktop_focus();
        self.notification_ui.last_workspace = Arc::downgrade(&self.durable);
        let mut sessions = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(card_session)
            .collect::<Vec<_>>();
        sessions.sort_unstable();
        sessions.dedup();
        let focused = focus
            .2
            .then_some(focus.0)
            .flatten()
            .and_then(|id| self.card_state(id))
            .filter(|card| self.pane_is_active(card.id))
            .and_then(card_session);
        let focused_target = focus.2.then_some(focus.0).flatten().and_then(|id| {
            let CardRuntime::PullRequests(pane) = self.cards.get(&id)? else {
                return None;
            };
            let target = (pane.review.target()).filter(|_| pane.branch.is_none())?;
            self.refresh_ui
                .review_requests
                .target(&target.repository, target.pull_request.number)
        });
        let presence = Presence {
            window: instance::window_slot().into(),
            application: Default::default(),
            focused_target,
            sessions,
            focused,
        };
        let focus_changed = {
            let mut previous = self
                .notification_ui
                .presence
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let changed =
                previous.focused != focused || previous.focused_target != presence.focused_target;
            *previous = presence.clone();
            changed
        };
        let unattended = self.left_in_front();
        let keep_fresh = self.settings.notifications.while_focused || unattended;
        // What the window shows can change with nobody there to read it.
        let returned = focus_changed && !unattended;
        let mut read = crate::notifications::focused_notice_ids(
            &self.notification_ui.snapshot,
            presence.focused_target.as_ref(),
            None,
            returned,
            keep_fresh,
        );
        let session_read = crate::notifications::focused_notice_ids(
            &self.notification_ui.snapshot,
            None,
            focused,
            returned,
            keep_fresh,
        );
        // Delivery presence changes immediately, but implicit Session reads on
        // a visibility return share the sidebar's qualified dwell. Preserve
        // the existing policy for fresh alerts while the parent stays visible.
        if self.notification_ui.visible_pane == self.visible_attention_owner() {
            read.extend(session_read.into_iter().filter(|id| {
                self.notification_ui.visible_acknowledged
                    || (!focus_changed && !self.notification_ui.visible_notices.contains(id))
            }));
        }
        self.notification_ui
            .changed(|pending| pending.presence = Some(presence));
        for id in read {
            self.notification_ui.acknowledge(id);
        }
    }

    pub(super) fn review_alert_focus_changed(&mut self) {
        self.notification_ui.last_workspace = Weak::new();
        self.sync_notification_presence();
    }

    fn can_open_in_automations(&self) -> bool {
        !self.workspace_inputs_blocked()
            && !self.focused_repository_is_saving()
            && self.window_exit.exit.is_none()
            && self.workspace.pending_close().is_none()
            && !self.window_exit.update_prepared
            && self.automation_ui.can_open_run()
    }

    pub(super) fn update_notifications(&mut self, action: Action) -> Task<Message> {
        if matches!(&action, Action::Activated(target) if !matches!(target, Target::SessionInbox(_)))
        {
            self.notification_ui.inbox_activation = None;
        }
        if matches!(&action, Action::Activated(_)) {
            self.asked_from_outside();
            self.notification_ui.session_activation = None;
            self.notification_ui.merged_worktree_activation = None;
            self.notification_ui.activation_attempt = None;
            self.notification_ui.activation_generation =
                self.notification_ui.activation_generation.wrapping_add(1);
        }
        match action {
            Action::HostBound(run) => {
                self.device_ui.statuses.reached(&run);
                self.notification_ui.snapshot_host = None;
                self.notification_ui.host = Some(run);
                // The daemon is there, so what it didn't take while it was
                // away needn't wait.
                self.notification_ui.deliver_pending();
                // Watching again after a disconnect or outage: catch live
                // panes up once, merged with `DaemonHealth`'s return signal.
                self.live_panes_host_bound()
            }
            Action::HostDisconnected => {
                if self.notification_ui.host.take().is_some() {
                    self.notification_ui.snapshot_host = None;
                    self.live_panes.note_host_disconnected(Instant::now());
                }
                Task::none()
            }
            Action::Activated(Target::Automation { id, .. }) => {
                if !self.can_open_in_automations() {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "Close any open dialog and finish any open edit, then find this bot under Bots.",
                    ));
                    return self.activate_main_window(None);
                }
                // Its page says why it is paused, or what it waits for, as it
                // stands now, and reports a read that fails.
                let open = self.open_automation(id);
                Task::batch([open, self.activate_main_window(None)])
            }
            Action::AutomationRequestsChanged(repository) => {
                self.automation_requests_changed(repository.as_deref())
            }
            Action::AutomationsChanged => {
                self.automations_changed(true);
                self.read_steward_queue()
            }
            Action::CandidatesChanged => self.candidates_changed(),
            Action::AutomationsUnwatched => {
                self.automations_changed(false);
                Task::none()
            }
            Action::CommandsChanged => self.update_commands(super::command_ui::Action::Changed),
            Action::CommandRequestsChanged => self.command_requests_changed(),
            Action::Unfinished(reply) => {
                self.unfinished_changed(reply);
                Task::none()
            }
            Action::LimitWaits(waits) => {
                self.limit_waits_told(waits);
                Task::none()
            }
            Action::DeviceNoticesAppear(place) => {
                if let Some(desktop) = &mut self.notification_ui.device_desktop {
                    desktop.place = Some(place);
                }
                Task::none()
            }
            Action::Attended(side) => {
                let left = self.left_in_front();
                // Losing touch with the other computer brings nobody here.
                if !left || side.is_some() {
                    self.notification_ui.attended = side;
                }
                if left && !self.left_in_front() {
                    // The dwell that ended meanwhile read nothing.
                    self.notification_ui.visible_pane = None;
                }
                Task::none()
            }
            Action::Used => {
                if self.left_in_front() {
                    self.notification_ui.attended = Some(Side::of_window(instance::window_slot()));
                    self.notification_ui.visible_pane = None;
                    match &self.notification_ui.device_desktop {
                        Some(desktop) => desktop.used(),
                        None => self
                            .notification_ui
                            .changed(|pending| pending.used = Some(Instant::now())),
                    }
                }
                Task::none()
            }
            Action::Snapshot(snapshot) => {
                // Also sent when only what belongs on this desktop changed.
                if let Some(desktop) = &self.notification_ui.device_desktop {
                    desktop.look();
                }
                self.notification_ui.snapshot_host = self
                    .notification_ui
                    .host
                    .as_ref()
                    .map(|run| run.proof.clone());
                self.notification_ui.snapshot_backend = lifecycle_backend();
                if snapshot.diagnostic != self.notification_ui.snapshot.diagnostic
                    && let Some(diagnostic) = &snapshot.diagnostic
                {
                    self.status = Some(TransientNotice::warning(
                        Raised::Background,
                        diagnostic.clone(),
                    ));
                }
                self.notification_ui.acknowledged.retain(|id| {
                    snapshot
                        .notices
                        .iter()
                        .any(|notice| notice.id == *id && !notice.acknowledged)
                });
                // A daemon that has yet to open its journal says it is empty.
                if !snapshot.notices.is_empty() {
                    let noticed: BTreeSet<_> =
                        snapshot.notices.iter().map(|notice| notice.id).collect();
                    let state = &mut self.notification_ui;
                    state.applied_reads.retain(|id| noticed.contains(id));
                    if !std::mem::replace(&mut state.heard_journal, true) {
                        // Whether these were read before or after the marks
                        // this window restored is unknown, and a mark may be
                        // of news without a notice, as a terminal bell is.
                        state.applied_reads.extend(
                            snapshot
                                .notices
                                .iter()
                                .filter(|notice| notice.acknowledged)
                                .map(|notice| notice.id),
                        );
                    }
                }
                self.notification_ui.snapshot = snapshot;
                self.sync_read_run_attention();
                self.sync_merged_worktree_notices();
                let AttentionUpdates {
                    unread,
                    reads,
                    read,
                    concerns,
                    background_failures,
                } = self.notification_attention_updates(&self.notification_ui.snapshot);
                self.apply_reads_elsewhere(reads, read);
                self.sidebar_state.set_update_concerns(concerns);
                self.notification_ui.background_failures = background_failures;
                self.refresh_automation_attention();
                for card in unread {
                    self.observe_agent_update_for_card(card);
                }
                self.notification_ui.preview_generation =
                    self.notification_ui.preview_generation.wrapping_add(1);
                let generation = self.notification_ui.preview_generation;
                for (rank, notice) in self.notification_ui.snapshot.notices.iter().enumerate() {
                    if !notice.acknowledged
                        && notice.event.content.is_some()
                        && !self.notification_ui.acknowledged.contains(&notice.id)
                        && let Some(session) = notice.event.source_session()
                    {
                        if let Some(cached) = self.notification_ui.previews.get_mut(&session) {
                            if cached.seen == generation {
                                continue;
                            }
                            if cached.notice == notice.id {
                                cached.rank = rank;
                                cached.seen = generation;
                                continue;
                            }
                        }
                        let message =
                            crate::notifications::presentation::message(&notice.event, true);
                        self.notification_ui.previews.insert(
                            session,
                            Preview {
                                notice: notice.id,
                                rank,
                                text: format!("{}\n{}", message.title, message.body),
                                seen: generation,
                            },
                        );
                    }
                }
                self.notification_ui
                    .previews
                    .retain(|_, cached| cached.seen == generation);
                self.refresh_sidebar_channels();
                self.notification_ui.last_workspace = Weak::new();
                self.sync_notification_presence();
                Task::none()
            }
            Action::ReviewsReported(result) => {
                if let Err(error) = result {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::Background,
                            "Couldn't send desktop alerts for new review requests.",
                        )
                        .with_cause(error),
                    );
                }
                Task::none()
            }
            Action::Activated(Target::PullRequest(request)) => {
                // Desktop alerts bring the application forward. Opening a review
                // remains an explicit action in the Pull requests UI.
                let target = Target::PullRequest(request);
                let ids = self
                    .notification_ui
                    .snapshot
                    .notices
                    .iter()
                    .filter(|notice| notice.event.target == target)
                    .map(|notice| notice.id)
                    .collect::<Vec<_>>();
                for id in ids {
                    self.notification_ui.acknowledge(id);
                }
                self.activate_main_window(None)
            }
            Action::Activated(Target::MergedWorktree(worktree)) => {
                let generation = self.notification_ui.activation_generation;
                let worktree_path = worktree.worktree.clone();
                self.notification_ui.merged_worktree_activation = Some((worktree, generation));
                let navigate = self.try_merged_worktree_activation();
                let expiry = if self.notification_ui.merged_worktree_activation.is_some() {
                    cosmic::task::future(async move {
                        tokio::time::sleep(Duration::from_secs(15)).await;
                        Message::NotificationUi(Action::MergedWorktreeActivationExpired {
                            worktree: worktree_path,
                            generation,
                        })
                    })
                } else {
                    Task::none()
                };
                Task::batch([navigate, expiry, self.activate_main_window(None)])
            }
            Action::MergedWorktreeActivationExpired {
                worktree,
                generation,
            } => {
                if self
                    .notification_ui
                    .merged_worktree_activation
                    .as_ref()
                    .is_some_and(|(pending, pending_gen)| {
                        pending.worktree == worktree && *pending_gen == generation
                    })
                {
                    self.notification_ui.merged_worktree_activation = None;
                    let blocked = self.activation_blocked();
                    let message = if blocked {
                        "Finish any open dialog or edit, then find this merged worktree in Projects."
                    } else {
                        "That merged worktree is no longer open in Projects."
                    };
                    self.status = Some(TransientNotice::warning(Raised::Asked, message));
                }
                Task::none()
            }
            Action::Activated(Target::SessionInbox(lineage)) => {
                let operation = uuid::Uuid::new_v4();
                self.notification_ui.inbox_activation = Some((lineage, operation));
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || resolve_inbox(lineage))
                        .await
                        .unwrap_or(Err(()));
                    Message::NotificationUi(Action::InboxResolved {
                        lineage,
                        operation,
                        result: result.map(Box::new),
                    })
                })
            }
            Action::InboxResolved {
                lineage,
                operation,
                result,
            } => {
                if self.notification_ui.inbox_activation != Some((lineage, operation)) {
                    return Task::none();
                }
                self.notification_ui.inbox_activation = None;
                let session = result.ok().map(|fresh| *fresh).filter(|fresh| self.durable.cards.iter().any(|card| {
                    card.existence.is_open() && matches!(&card.kind, CardKind::Terminal(current) if same_live_terminal(current, fresh))
                }));
                let Some(session) = session else {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "The recipient terminal is no longer available here. Messages remain unread.",
                    ));
                    return self.activate_main_window(None);
                };
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "Messages remain unread. Run cagents inbox in the recipient terminal.",
                ));
                self.update_notifications(Action::Activated(Target::Session(session.id)))
            }
            Action::Activated(Target::Session(session)) => {
                // Inventory/model adoption may arrive after the activation watch.
                self.notification_ui.session_activation = Some(session);
                let generation = self.notification_ui.activation_generation;
                let focus = self.retry_notification_activation();
                let expiry = if self.notification_ui.session_activation.is_some() {
                    expire_session_activation(session, generation)
                } else {
                    Task::none()
                };
                Task::batch([focus, expiry, self.activate_main_window(None)])
            }
            Action::SessionActivationExpired {
                session,
                generation,
            } => {
                if self.notification_ui.session_activation != Some(session)
                    || self.notification_ui.activation_generation != generation
                {
                    return Task::none();
                }
                // What is open in front was never the pane's fault: once that
                // is finished, the pane may still come forward.
                if self.activation_blocked() {
                    return expire_session_activation(session, generation);
                }
                // Told, the person goes on. A pane arriving later must not
                // take the window from what they went on to.
                self.notification_ui.session_activation = None;
                self.notification_ui.activation_attempt = None;
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    self.why_not_shown(session),
                ));
                Task::none()
            }
            Action::Activated(Target::AgentRun(run)) => {
                let raise = self.activate_main_window(None);
                if !self.can_open_in_automations() {
                    self.status = Some(run_not_opened());
                    return raise;
                }
                let generation = self.notification_ui.activation_generation;
                let view = self.workspace_view_generation;
                let focused = self.workspace.focused();
                Task::batch([
                    find_run_bot(run).map(move |bot| {
                        cosmic::Action::App(Message::NotificationUi(Action::RunBotFound {
                            run,
                            bot,
                            generation,
                            view,
                            focused,
                        }))
                    }),
                    raise,
                ])
            }
            Action::RunBotFound {
                run,
                bot,
                generation,
                view,
                focused,
            } => {
                // Another notice was opened, or the person went on elsewhere.
                if generation != self.notification_ui.activation_generation
                    || view != self.workspace_view_generation
                    || focused != self.workspace.focused()
                {
                    return Task::none();
                }
                if !self.can_open_in_automations() {
                    self.status = Some(run_not_opened());
                    return Task::none();
                }
                self.open_bot_run(run, bot)
            }
            Action::Test => {
                if std::mem::replace(&mut self.notification_ui.testing, true) {
                    return Task::none();
                }
                // Its own connection, so the answer is not queued behind the
                // presence and acknowledgement traffic of the control thread.
                // The desktop tested is the one these settings are for.
                cosmic::task::future(async {
                    let outcome = tokio::task::spawn_blocking(|| {
                        connect_here()?
                            .send_test_notification()
                            .map_err(|error| error.to_string())
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::NotificationUi(Action::Tested(outcome))
                })
            }
            Action::Tested(outcome) => {
                self.notification_ui.testing = false;
                self.status = Some(test_notice(outcome));
                Task::none()
            }
            Action::Failed(error) => {
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Background,
                        "Couldn't update desktop alerts for this window, so some may be missed or out of date.",
                    )
                    .with_cause(error),
                );
                Task::none()
            }
        }
    }

    pub(super) fn try_merged_worktree_activation(&mut self) -> Task<Message> {
        let Some((worktree, _)) = self.notification_ui.merged_worktree_activation.clone() else {
            return Task::none();
        };
        if self.activation_blocked() {
            return Task::none();
        }
        let found = self.sidebar_model.projects.iter().find_map(|project| {
            project
                .worktrees
                .iter()
                .find(|row| row.path == worktree.worktree)
                .map(|row| (project.id, row.id, row.created_at_unix_ms))
        });
        let Some((project_id, worktree_id, birth)) = found else {
            return Task::none();
        };
        self.notification_ui.merged_worktree_activation = None;
        let ids = self
            .notification_ui
            .snapshot
            .notices
            .iter()
            .filter(|notice| {
                matches!(
                    &notice.event.target,
                    Target::MergedWorktree(mw) if mw.worktree == worktree.worktree
                )
            })
            .map(|notice| notice.id)
            .collect::<Vec<_>>();
        for id in ids {
            self.notification_ui.acknowledge(id);
        }
        self.chrome_ui.projects_collapsed = false;
        if let Some(project) = self.sidebar_model.project(project_id) {
            self.sidebar_state
                .reveal_worktree(project, worktree_id, true);
        }
        let (opened, task) =
            self.open_sidebar_checkout(project_id, worktree.worktree.clone(), birth);
        if opened {
            task
        } else if !self.project_ui.deleting_directory(&worktree.worktree)
            && !self.awaiting_device_checkouts(project_id)
        {
            self.select_worktree(worktree.worktree, false)
        } else {
            Task::none()
        }
    }

    /// Whether something in front keeps a clicked notice from opening yet.
    fn activation_blocked(&self) -> bool {
        self.window_exit.exit.is_some()
            || self.workspace_inputs_blocked()
            || self.focused_repository_is_saving()
            || self.window_exit.update_prepared
    }

    /// Whether `card` is in a channel whose project this window has yet to load.
    fn awaits_project(&self, card: CardId) -> bool {
        self.durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .is_some_and(|channel| self.sidebar_model.project(channel.project_id).is_none())
    }

    /// Why the pane that shows `session` hasn't come forward.
    fn why_not_shown(&self, session: TerminalId) -> &'static str {
        use super::automation_ui::{PLACE_UNKNOWN, PROJECT_NOT_LOADED, WORKTREE_NOT_LOADED};
        use crate::agent_execution::Placement;
        let owners: Vec<_> = self.session_owners(session).collect();
        if owners.iter().any(|agent| {
            let card = CardId::from_uuid(agent.id.as_uuid());
            self.shared_views.automation_interaction.opening(card)
        }) {
            return "It's still opening. Its tab will open when it's ready.";
        }
        let shows = |card: &&CardState| {
            card.existence.is_open()
                && !self.closes_out_of_sight(card.id)
                && (card_session(card) == Some(session)
                    || owners
                        .iter()
                        .any(|agent| agent.id.as_uuid() == card.id.as_uuid()))
        };
        let panes: Vec<_> = self.durable.cards.iter().filter(shows).collect();
        if panes.is_empty() {
            return "This agent's pane is not open in this window.";
        }
        if panes.iter().any(|card| self.awaits_project(card.id)) {
            return PROJECT_NOT_LOADED;
        }
        let managed = self.resolved_activation_agent(session);
        if panes.iter().any(|card| {
            self.shared_views.quarantined.contains(&card.id)
                || managed.as_ref().is_some_and(|activation| {
                    activation.agent.id.as_uuid() == card.id.as_uuid() && !activation.runs_in(card)
                })
        }) {
            return super::shared_views::FENCED_PANE_EXPLANATION;
        }
        if let [agent] = owners[..]
            && let Some(scope) = self.workspace_model.agent_view_scope(agent)
            && let Placement::Worktree { path, .. } = scope
            && self.worktree_view_scope(path).as_ref() != Some(scope)
            && self.agent_bot_strip(agent).is_none()
        {
            return WORKTREE_NOT_LOADED;
        }
        PLACE_UNKNOWN
    }

    /// The agents not closed that run `session`, more than one where the
    /// registry is in doubt.
    fn session_owners(
        &self,
        session: TerminalId,
    ) -> impl Iterator<Item = &crate::agent_execution::Agent> {
        self.workspace_model.agents.iter().filter(move |agent| {
            !agent.closed
                && (agent
                    .session
                    .as_ref()
                    .is_some_and(|owner| owner.id() == session)
                    || agent
                        .console
                        .as_ref()
                        .is_some_and(|owner| owner.id == session))
        })
    }

    /// The pane that showed `session` and that this window closed. An agent's
    /// own pane answers for it, whatever another pane shows; for a session
    /// without an agent, an open pane does before a closed one.
    fn closed_session_pane(&self, session: TerminalId) -> Option<&CardState> {
        let mut owners = self.session_owners(session);
        if let Some(agent) = owners.next() {
            if owners.next().is_some() {
                return None;
            }
            // One a save only left out is mounted again like one never shown.
            let returning_as_chat = matches!(
                &agent.session,
                Some(crate::agent_execution::HostedSession::Chat(chat)) if chat.id == session
            );
            return self
                .closed_pane(CardId::from_uuid(agent.id.as_uuid()))
                .filter(|card| {
                    !(if returning_as_chat {
                        cagents_window_store::card_may_return_as_chat(card)
                    } else {
                        cagents_window_store::chat_may_return(card)
                    })
                });
        }
        // Until the registry is read, an agent may yet turn out to have it.
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return None;
        }
        let shows = |card: &&CardState| card_session(card) == Some(session);
        let panes: Vec<_> = self.durable.cards.iter().filter(shows).collect();
        if panes
            .iter()
            .any(|card| card.existence.is_open() && !self.returned_close_is_hidden(card.id))
        {
            return None;
        }
        let mut recent = self.recently_closed.iter().rev().map(|(card, _)| card);
        panes.first().copied().or_else(|| recent.find(shows))
    }

    pub(super) fn retry_notification_activation(&mut self) -> Task<Message> {
        if self.notification_ui.merged_worktree_activation.is_some() {
            return self.try_merged_worktree_activation();
        }
        let Some(session) = self.notification_ui.session_activation else {
            return Task::none();
        };
        let blocked = self.activation_blocked();
        if self
            .notification_ui
            .activation_attempt
            .as_ref()
            .is_some_and(|(workspace, was_blocked, identity, sequence)| {
                workspace.as_ptr() == Arc::as_ptr(&self.durable)
                    && *was_blocked == blocked
                    && *identity == self.workspace_model.identity
                    && *sequence == self.workspace_model.sequence
            })
        {
            return Task::none();
        }
        self.notification_ui.activation_attempt = Some((
            Arc::downgrade(&self.durable),
            blocked,
            self.workspace_model.identity,
            self.workspace_model.sequence,
        ));
        if blocked {
            return Task::none();
        }
        #[cfg(test)]
        {
            self.notification_ui.activation_attempts += 1;
        }
        // Straight to the saved chat: a session link would come back here for
        // the open pane it may find.
        if let Some(closed) = self.closed_session_pane(session).cloned() {
            self.notification_ui.session_activation = None;
            self.notification_ui.activation_attempt = None;
            return self
                .reopen_closed_chat(&closed, "")
                .unwrap_or_else(Task::none);
        }
        // A scheduled agent can remain headless in this window. Only this
        // explicit user activation may mount its exact authenticated descriptor.
        let managed = self.resolved_activation_agent(session);
        if managed.is_none() && self.session_owners(session).next().is_some() {
            // Invalid authoritative membership also fences a retained local
            // projection. It cannot silently downgrade to an unmanaged pane.
            return Task::none();
        }
        let existing = if let Some(activation) = &managed {
            let canonical = CardId::from_uuid(activation.agent.id.as_uuid());
            // One a save only left out is mounted again like one never shown.
            let returning_as_chat = matches!(
                activation.owner(),
                crate::agent_execution::HostedSession::Chat(_)
            );
            self.durable
                .cards
                .iter()
                .find(|card| card.id == canonical)
                .filter(|card| {
                    !(if returning_as_chat {
                        cagents_window_store::card_may_return_as_chat(card)
                    } else {
                        cagents_window_store::chat_may_return(card)
                    })
                })
        } else {
            // Inventory-only aliases have no model AgentId yet. An open exact
            // session is usable; an older closed alias must not shadow it.
            self.durable
                .cards
                .iter()
                .find(|card| card.existence.is_open() && card_session(card) == Some(session))
        };
        if let (Some(activation), Some(card)) = (&managed, existing)
            && !activation.runs_in(card)
        {
            return Task::none();
        }
        let existing = existing.map(|card| card.id);
        if let Some(activation) = &managed
            && matches!(
                activation.agent.origin,
                crate::agent_execution::Origin::Automation { .. }
            )
            && let Some(open) = self.open_automation_pane_before(
                CardId::from_uuid(activation.agent.id.as_uuid()),
                activation.owner().clone(),
                super::automation_pane::Interaction::Notification(
                    self.notification_ui.activation_generation,
                ),
            )
        {
            return open;
        }
        let mut adopted = Task::none();
        let id = if let Some(id) = existing {
            if let Some(activation) = &managed {
                adopted = self
                    .adopt_execution_agent_activation_display(
                        &activation.agent,
                        activation.display.clone(),
                        activation.session.clone(),
                    )
                    .unwrap_or_else(Task::none);
                self.refresh_sidebar_channels();
                self.persist();
            }
            id
        } else {
            let Some(activation) = &managed else {
                return Task::none();
            };
            if self.refuse_workspace_write() {
                self.notification_ui.session_activation = None;
                self.notification_ui.activation_attempt = None;
                return Task::none();
            }
            // General managed adoption belongs to the model/inventory path.
            // Only explicit automation activation may mount a headless actor.
            if !matches!(
                activation.agent.origin,
                crate::agent_execution::Origin::Automation { .. }
            ) {
                return Task::none();
            }
            let Some(task) = self.adopt_execution_agent_activation_display(
                &activation.agent,
                activation.display.clone(),
                activation.session.clone(),
            ) else {
                return Task::none();
            };
            adopted = task;
            self.refresh_sidebar_channels();
            self.persist();
            CardId::from_uuid(activation.agent.id.as_uuid())
        };
        if self.awaits_project(id) {
            return Task::none();
        }
        let focus = self.focus_attention_card(id);
        if self.workspace.focused() == Some(id) {
            self.notification_ui.session_activation = None;
            self.notification_ui.activation_attempt = None;
        }
        Task::batch([adopted, focus])
    }

    pub(super) fn finish_notification_pane_open(&mut self, generation: u64, opened: bool) -> bool {
        if self.notification_ui.activation_generation != generation
            || self.notification_ui.session_activation.is_none()
        {
            return false;
        }
        self.notification_ui.activation_attempt = None;
        if !opened {
            self.notification_ui.session_activation = None;
        }
        opened
    }

    fn notification_attention_updates(&self, snapshot: &Snapshot) -> AttentionUpdates {
        use crate::{notifications::Kind, sidebar::UpdateConcern};
        let mut updates = AttentionUpdates::default();
        if snapshot.notices.is_empty() {
            return updates;
        }
        let cards = self.notification_attention_cards();
        for notice in &snapshot.notices {
            if self.notification_ui.acknowledged.contains(&notice.id)
                || (notice.acknowledged && self.notification_ui.applied_reads.contains(&notice.id))
            {
                continue;
            }
            let card = notice
                .event
                .source_session()
                .and_then(|session| cards.get(&session).copied().flatten());
            let Some(card) = card else {
                if !notice.acknowledged
                    && let Target::AgentRun(run) = notice.event.target
                    && matches!(notice.event.evidence.kind, Kind::Failed | Kind::Interrupted)
                {
                    updates.background_failures.insert(notice.id, run);
                }
                continue;
            };
            if notice.acknowledged {
                updates.reads.push(notice.id);
                updates.read.insert(card);
                continue;
            }
            updates.unread.insert(card);
            let concern = match notice.event.evidence.kind {
                Kind::Failed if notice.event.evidence.out_of_usage() => continue,
                Kind::Failed => UpdateConcern::Failed,
                Kind::Interrupted => UpdateConcern::Unconfirmed,
                _ => continue,
            };
            updates
                .concerns
                .entry(card)
                .and_modify(|kept| *kept = (*kept).max(concern))
                .or_insert(concern);
        }
        updates.read.retain(|card| !updates.unread.contains(card));
        updates
    }

    /// Takes the mark off the cards whose news was read in another window or
    /// on a phone. It comes before the rest of what the notices say, so the
    /// Attention list keeps their rows in place as it does for a read here.
    /// Nothing is sent back: the journal is where these reads come from.
    fn apply_reads_elsewhere(&mut self, reads: Vec<uuid::Uuid>, read: BTreeSet<CardId>) {
        self.notification_ui.applied_reads.extend(reads);
        self.read_card_updates(&read.into_iter().collect::<Vec<_>>());
    }

    /// Journal and workspace-model watches are independent. Reconsider retained
    /// unread evidence after canonical pane/scope reconciliation, without
    /// waiting for a second journal snapshot or adopting/reading a pane.
    pub(super) fn reproject_notification_unread(&mut self) {
        let AttentionUpdates {
            unread: cards,
            reads,
            read,
            concerns,
            background_failures,
        } = self.notification_attention_updates(&self.notification_ui.snapshot);
        let read_elsewhere = !read.is_empty();
        self.apply_reads_elsewhere(reads, read);
        let concerns_changed = self.sidebar_state.set_update_concerns(concerns);
        if self.notification_ui.background_failures != background_failures {
            self.notification_ui.background_failures = background_failures;
            self.refresh_automation_attention();
        }
        if cards.is_empty() && !concerns_changed && !read_elsewhere {
            return;
        }
        for card in cards {
            self.observe_agent_update_for_card(card);
        }
        self.refresh_sidebar_channels();
    }

    /// Attribution grants no adoption, focus, startup, persistence or read.
    /// Local inventory-only sessions must be unique. Any raw managed member
    /// fences that fallback, including rejected/ambiguous canonical ownership.
    pub(super) fn notification_attention_cards(&self) -> HashMap<TerminalId, Option<CardId>> {
        #[cfg(test)]
        self.shared_views
            .notification_attribution_count
            .set(self.shared_views.notification_attribution_count.get() + 1);
        let mut cards = HashMap::new();
        for card in self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
        {
            if let Some(session) = card_session(card) {
                cards
                    .entry(session)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(card.id));
            }
        }
        let mut owners = HashMap::new();
        for agent in self
            .workspace_model
            .agents
            .iter()
            .filter(|agent| !agent.closed)
        {
            let primary = agent.session.as_ref().map(|session| session.id());
            let console = agent.console.as_ref().map(|session| session.id);
            for session in primary
                .into_iter()
                .chain(console.filter(|session| Some(*session) != primary))
            {
                owners
                    .entry(session)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(agent));
            }
        }
        let index = crate::workspace_model::views::ManagedDisplayIndex::new(&self.workspace_model);
        for (session, owner) in owners {
            let canonical = owner.and_then(|agent| {
                let resolved = self.resolved_agent_display(agent, session, &index)?;
                let canonical = CardId::from_uuid(agent.id.as_uuid());
                let card = self
                    .card_state(canonical)
                    .filter(|card| card.existence.is_open())?;
                let local = match &card.kind {
                    CardKind::Chat(session) => {
                        crate::agent_execution::HostedSession::Chat(session.clone())
                    }
                    CardKind::Terminal(session) => {
                        crate::agent_execution::HostedSession::Terminal(session.clone())
                    }
                    _ => return None,
                };
                resolved.session.same_process(&local).then_some(canonical)
            });
            cards.insert(session, canonical);
        }
        cards
    }

    fn resolved_activation_agent(&self, session: TerminalId) -> Option<ManagedActivation> {
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return None;
        }
        // Count raw owners before projection. A rejected duplicate must not
        // disappear from the ambiguity fence merely because one pane matches.
        let mut owners = self.session_owners(session);
        let agent = owners.next()?;
        if owners.next().is_some() {
            return None;
        }
        let index = crate::workspace_model::views::ManagedDisplayIndex::new(&self.workspace_model);
        self.resolved_agent_display(agent, session, &index)
    }

    fn resolved_agent_display(
        &self,
        agent: &crate::agent_execution::Agent,
        session: TerminalId,
        index: &crate::workspace_model::views::ManagedDisplayIndex<'_>,
    ) -> Option<ManagedActivation> {
        use crate::agent_execution::Placement;
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
            return None;
        }
        let resolved = index.activation_display(agent, session)?;
        let display = resolved.display;
        let owner = resolved.session;
        let repository = match &display.scope {
            Placement::Channel(id) => {
                let shared = self.workspace_model.channel(*id)?;
                let local = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == *id)?;
                let project = self.sidebar_model.project(local.project_id)?;
                if project.repository != shared.repository {
                    return None;
                }
                &shared.repository
            }
            Placement::Worktree { repository, path } => {
                if self.worktree_view_scope(path).as_ref() != Some(&display.scope)
                    && self.agent_bot_strip(agent).is_none()
                {
                    return None;
                }
                repository
            }
        };
        // The agent may be shown in another project's channel than the one
        // it works in, with or without its pane yet (#6630): its placement
        // says where, as long as that project is still open.
        if self.project_ui.closed.contains(repository)
            || self.workspace_model.closed_projects.contains(repository)
        {
            return None;
        }
        Some(ManagedActivation {
            agent: agent.clone(),
            display,
            session: owner,
        })
    }

    pub(super) fn notification_subscription(&self) -> Subscription<Message> {
        Subscription::run_with(Source(self.notification_ui.receiver.clone()), stream)
            .map(Message::NotificationUi)
    }
}

#[cfg(test)]
fn activation_session(
    agent: &crate::agent_execution::Agent,
) -> Option<crate::agent_execution::HostedSession> {
    if agent.spec.surface == crate::agent_execution::Surface::Terminal {
        agent
            .console
            .clone()
            .map(crate::agent_execution::HostedSession::Terminal)
    } else {
        agent.session.clone()
    }
}

/// Asks again in a minute whether what was clicked for `session` still waits.
fn expire_session_activation(session: TerminalId, generation: u64) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        Message::NotificationUi(Action::SessionActivationExpired {
            session,
            generation,
        })
    })
}

fn test_notice(outcome: Result<TestOutcome, String>) -> TransientNotice {
    match outcome {
        // macOS posts through Script Editor, which reports nothing back:
        // a notice its notification permission refuses still looks sent.
        Ok(TestOutcome::Sent) if cfg!(target_os = "macos") => TransientNotice::success(
            Raised::Asked,
            "Test notification handed to macOS. It comes from Script Editor; if none appeared, allow Script Editor in System Settings > Notifications.",
        ),
        Ok(TestOutcome::Sent) => TransientNotice::success(
            Raised::Asked,
            "Test notification sent. Your desktop decides how it looks and whether it plays a sound.",
        ),
        Ok(TestOutcome::Unavailable(error)) => TransientNotice::failure(
            Raised::Asked,
            "Your desktop's notification service isn't available, so the test notification wasn't shown.",
            error,
        ),
        Ok(TestOutcome::TimedOut) => TransientNotice::error(
            Raised::Asked,
            "Your desktop's notification service did not answer in time.",
        ),
        Err(error) => TransientNotice::failure(
            Raised::Asked,
            "Couldn't send a test notification, because cagents' background service didn't answer. Try again.",
            error,
        ),
    }
}

pub(super) fn card_session(card: &CardState) -> Option<TerminalId> {
    match &card.kind {
        CardKind::Terminal(session) => Some(session.id),
        CardKind::Chat(session) => Some(session.id),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct Source(async_channel::Receiver<Action>);
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}
impl Eq for Source {}
impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
    }
}
fn stream(source: &Source) -> Pin<Box<dyn iced::futures::Stream<Item = Action> + Send>> {
    Box::pin(iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move { receiver.recv().await.ok().map(|action| (action, receiver)) },
    ))
}

#[cfg(test)]
mod activation_tests;
