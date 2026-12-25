//! A launched window checks its saved workspace and reports any panes that
//! still need attention.
use super::*;
use crate::{agent::Provider, terminal::ipc::StartupState};

/// While the daemon is ready, no visible pane settling for longer than this
/// means waiting further only delays window readiness; the gate emits
/// `ready-with-pane-notes` so the window opens cleanly while slow panes keep
/// reconnecting in the background.
const NO_PROGRESS: Duration = Duration::from_secs(15);
/// How often the gate asks the daemon about its startup recovery.
const INSPECT_EVERY: Duration = Duration::from_secs(1);
/// How long a window whose panes have all settled waits for the answer to its
/// first settled-phase inspection before saving without one. A local worker
/// gives up within two 5 s control IO bounds, the handshake and the request;
/// the rest allows for a blocking pool that is busy just after an update.
const SETTLED_ANSWER_BOUND: Duration = Duration::from_secs(15);
/// Most panes a notice names; the rest are counted.
const NAMED_PANES: usize = 8;
/// Longest pane title a notice repeats, in characters.
const MAX_PANE_TITLE_CHARS: usize = 60;
/// The launcher reads one handshake line of at most 4 KiB; the daemon's
/// reason must leave room for the rest of the sentence.
const MAX_DAEMON_DETAIL_BYTES: usize = 1024;

mod retries;

/// The launcher's deadline starts when it spawns this process, and the gate's
/// budget when the window opens. This covers the daemon handshake and state
/// loading in between, so the launcher's generic timeout does not replace the
/// report naming what is stuck. Everything spent here is taken from a daemon's
/// restore, including for a window with no panes of its own, and running past
/// it only makes the launcher's report less specific.
const LAUNCHER_MARGIN: Duration = Duration::from_secs(5);
/// The longest report sent to the launcher. Its limit on one line is 4 KiB
/// (`MAX_UI_LAUNCH_HANDSHAKE_BYTES`), past which it closes the window; this
/// leaves room for the line's prefix.
const MAX_REPORT_BYTES: usize = crate::control::MAX_UI_LAUNCH_HANDSHAKE_BYTES - 128;
const DETAILS_LABEL: &str = " Details: ";
/// What [`crate::workspace_model::REGISTRY_UNAVAILABLE`], which only programs
/// compare, means to a person.
pub(super) const REGISTRY_UNREAD: &str = "the background service could not open its record of them";

#[derive(Default)]
pub(super) struct State {
    pub(super) initial_panes: startup_restore::InitialPanes,
    opened: Option<Instant>,
    /// Fixed from the inventory announced to the launcher, which fixes its own
    /// deadline from that announcement once.
    budget: Option<Duration>,
    saving: bool,
    reported: bool,
    /// The daemon kept its original owners, so no pane they hold reconnects
    /// while that daemon runs.
    retained: bool,
    /// What this window last reported, so a failed update's notice that only
    /// repeats it is not shown twice.
    reported_notice: Option<String>,
    /// This window's standing startup report says that something was still
    /// loading or reconnecting, which finishing it withdraws.
    awaits_loading: bool,
    /// Panes named by this window's standing startup warning.
    pane_notice: Vec<ReportedPane>,
    /// The last accepted restore state for the daemon, independent of which
    /// panes still need verification in the launch report.
    restoring: Option<RestoreProgress>,
    /// A daemon still restoring when the launcher received its report.
    late_restore: Option<LateRestore>,
    /// A durable current window proof awaiting the coordinator's completion.
    rechecked_job: Option<uuid::Uuid>,
    /// Terminals the gate is waiting on without anything settling them.
    pub(super) retries: retries::Retries,
    /// Since when a view this window shows has not been admitted.
    views_unready: Option<Instant>,
    /// What the gate last waited for, and when that or the daemon last moved.
    pending: Option<Pending>,
    progressed: Option<Instant>,
    /// Since when every pane has settled while the gate waits for the daemon,
    /// and when it first asked the daemon in that phase.
    settled: Option<Instant>,
    asked: Option<Instant>,
    /// The latest inspection in this phase could not reach the daemon.
    unavailable: bool,
    /// This phase accepted an answer, even one since dropped because its
    /// owners changed; the daemon has not been silent.
    answered: bool,
    /// An answer in this phase came from a reachable daemon, but not for
    /// exactly this window's connected owners; only a current answer clears it.
    mismatched: bool,
    /// An unreachable daemon is logged once per opening.
    warned: bool,
    /// A successful answer remains bound to its waiting phase and exact owner.
    daemon: Option<Observed>,
    inspecting: Option<InspectionContext>,
    /// An in-flight worker retains occupancy even after its result is retired.
    outstanding: Option<u64>,
    next_inspection: u64,
    inspected: Option<Instant>,
    #[cfg(test)]
    fixture_endpoint: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InspectionContext {
    ticket: u64,
    opened: Instant,
    /// `None` once every pane has settled.
    pending: Option<Pending>,
    owners: Vec<(CardId, crate::model::HostSessionProof)>,
}

#[derive(Clone, Debug)]
struct Observation {
    socket: PathBuf,
    proof: crate::model::HostSessionProof,
    state: StartupState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LateRestore {
    socket: PathBuf,
    proof: crate::model::HostSessionProof,
    connected_cards: HashSet<CardId>,
    last_answer: Instant,
}

struct RestoreProgress {
    owner: LateRestore,
    awaiting: u64,
}

#[derive(Clone, Debug)]
pub struct LateInspection {
    restore: LateRestore,
    outcome: Result<Observation, String>,
}

#[derive(Clone, Debug)]
struct Observed {
    context: InspectionContext,
    daemon: Observation,
}

#[derive(Clone, Debug)]
pub struct Inspection {
    context: InspectionContext,
    outcome: Result<Observation, String>,
}

/// What one check of the saved panes found.
struct Scan {
    admission: bool,
    panes: Vec<CardId>,
    failures: Vec<CardId>,
    out_of_step: Vec<CardId>,
    /// Fenced panes, whose saved session is not the one their agent runs,
    /// stay as saved: no wait settles them.
    fenced: Vec<CardId>,
    reasons: Vec<(CardId, String)>,
    views_stalled: Option<String>,
    registry_unavailable: bool,
}

/// What a waiting gate is still waiting for. Any change is progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pending {
    admission: bool,
    panes: Vec<CardId>,
}

enum StartupReport {
    PaneNotes(PaneNotes),
    Incomplete(String),
}

struct PaneNotes {
    message: String,
    panes: Vec<ReportedPane>,
}

#[derive(Clone)]
struct ReportedPane {
    card: CardId,
    source: SavedPaneSource,
    concern: PaneConcern,
    reason: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaneConcern {
    Reconnecting,
    Refused,
    DifferentOwner,
    Unverified,
}

#[derive(Clone)]
enum SavedPaneSource {
    Terminal(TerminalId),
    Chat {
        terminal: TerminalId,
        provider: Provider,
        conversation: Option<String>,
    },
    Other(std::mem::Discriminant<CardKind>),
}

impl SavedPaneSource {
    fn of(kind: &CardKind) -> Self {
        match kind {
            CardKind::Terminal(session) => Self::Terminal(session.id),
            CardKind::Chat(session) => Self::Chat {
                terminal: session.id,
                provider: session.launch.provider,
                conversation: session.launch.session_id.clone(),
            },
            kind => Self::Other(std::mem::discriminant(kind)),
        }
    }

    fn still_names(&self, kind: &CardKind) -> bool {
        match (self, kind) {
            (Self::Terminal(terminal), CardKind::Terminal(session)) => *terminal == session.id,
            (
                Self::Chat {
                    terminal,
                    provider,
                    conversation,
                },
                CardKind::Chat(session),
            ) => {
                *terminal == session.id
                    && *provider == session.launch.provider
                    && conversation
                        .as_ref()
                        .is_none_or(|id| session.launch.session_id.as_ref() == Some(id))
            }
            (Self::Other(original), kind) => *original == std::mem::discriminant(kind),
            _ => false,
        }
    }
}

impl StartupReport {
    #[cfg(any(target_os = "linux", test))]
    fn message(&self) -> &str {
        match self {
            Self::PaneNotes(notes) => &notes.message,
            Self::Incomplete(message) => message,
        }
    }
}

impl Scan {
    fn first_reason(&self) -> Option<&String> {
        self.reasons.first().map(|(_, reason)| reason)
    }
}

impl State {
    fn retire_inspections(&mut self) {
        self.inspecting = None;
        self.daemon = None;
        self.restoring = None;
        self.pending = None;
        self.settled = None;
        self.asked = None;
        self.unavailable = false;
        self.answered = false;
        self.mismatched = false;
    }

    pub(super) fn window_opened(&self) -> bool {
        self.opened.is_some()
    }

    pub(super) fn reset_views_unready(&mut self) {
        self.views_unready = None;
        self.progressed = None;
        self.retries.restart_windows();
    }

    /// Ends the window for a view that has not been admitted.
    #[cfg(test)]
    pub(super) fn expire_views_unready(&mut self) {
        if let Some(since) = &mut self.views_unready {
            *since -= retries::RETRY_WINDOW;
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn fixture_reported() -> Self {
        Self {
            reported: true,
            ..Self::fixture_opened()
        }
    }

    pub(super) fn reported_notice(&self) -> Option<&str> {
        self.reported_notice.as_deref()
    }

    /// Whether the gate accepted a daemon answer, is saving, and has reported.
    #[cfg(test)]
    pub(in crate::app) fn fixture_verdict(&self) -> (bool, bool, bool) {
        (self.daemon.is_some(), self.saving, self.reported)
    }

    /// Lets the next check ask the daemon again, as one whose request has been
    /// answered and whose interval has passed.
    #[cfg(test)]
    pub(in crate::app) fn fixture_ask_again(&mut self) {
        self.inspected = None;
        self.outstanding = None;
    }

    #[cfg(test)]
    pub(in crate::app) fn fixture_reported_saying(message: &str) -> Self {
        Self {
            reported_notice: Some(message.to_owned()),
            ..Self::fixture_reported()
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_opened() -> Self {
        Self {
            opened: Some(Instant::now()),
            fixture_endpoint: Some(PathBuf::from("/fixture/startup-inspection.sock")),
            ..Self::default()
        }
    }
}

impl Cagents {
    /// Cards belonging to this window's active/visible scope.
    ///
    /// Offscreen and historical panes reconnect asynchronously in the
    /// background and must not hold `ready` or trigger `recovery-incomplete:`.
    /// Returns `None` only for an unscoped workspace with no channels,
    /// projects, or active workspace selection.
    fn startup_visible_cards(&self) -> Option<HashSet<CardId>> {
        if let Some(active_channel) = self.durable.active_channel
            && !self.channel_ui.was_deleted(active_channel)
            && !self.channel_ui.is_deleting(active_channel)
            && let Some(channel) = self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == active_channel)
            && !self.project_ui.channel_is_parked(channel)
        {
            let mut visible = self.workspace.order().collect::<HashSet<_>>();
            visible.extend(channel.cards.iter().copied());
            return Some(visible);
        }
        if let Some(active_path) = self.active_workspace.as_deref() {
            let mut visible = self.workspace.order().collect::<HashSet<_>>();
            let channeled = self
                .durable
                .channels
                .iter()
                .flat_map(|channel| channel.cards.iter().copied())
                .collect::<HashSet<_>>();
            for card in self
                .durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open() && !channeled.contains(&card.id))
            {
                if self.card_worktree(card) == Some(active_path) {
                    visible.insert(card.id);
                }
            }
            return Some(visible);
        }
        if self.durable.channels.is_empty() && self.sidebar_model.projects.is_empty() {
            // Unscoped workspace (no channels or projects): every open card
            // belongs to the window's single workspace.
            return None;
        }
        // Home view with no active channel or worktree: only cards explicitly
        // mounted in the strip (typically none) hold ready.
        Some(self.workspace.order().collect())
    }

    fn startup_conversation_count(&self) -> usize {
        let visible = self.startup_visible_cards();
        self.durable
            .cards
            .iter()
            .filter(|card| {
                card.existence.is_open()
                    && visible
                        .as_ref()
                        .is_none_or(|visible| visible.contains(&card.id))
                    && match &card.kind {
                        CardKind::Chat(session) => {
                            !session.is_unstarted() && !self.retained_startup_draft(card.id)
                        }
                        CardKind::Terminal(session) => {
                            !terminal_ended(session) && !self.saved_terminal_ready(card.id)
                        }
                        _ => false,
                    }
            })
            .count()
    }

    /// An exact retained local copy is saved data, not a hosted pane admitted
    /// by this window. A pending marker on a shared pane alone cannot waive
    /// its original attachment/readiness requirement.
    fn retained_startup_draft(&self, card: CardId) -> bool {
        self.is_retained_chat_copy(card) && self.chat_awaiting_admission(card)
    }

    #[cfg(test)]
    pub(super) fn startup_pane_check(&self) -> Result<bool, String> {
        self.startup_pending().map(|pending| pending.is_none())
    }

    #[cfg(test)]
    pub(super) fn startup_pending(&self) -> Result<Option<Pending>, String> {
        self.inspect_startup_panes()
            .map_err(|report| report.message().to_owned())
    }

    /// What still keeps the gate waiting, or `None` once every saved pane has
    /// recovered.
    fn inspect_startup_panes(&self) -> Result<Option<Pending>, StartupReport> {
        let scan = self.startup_scan();
        if scan.admission || !scan.panes.is_empty() {
            return Ok(Some(Pending {
                admission: scan.admission,
                panes: scan.panes,
            }));
        }
        if !scan.out_of_step.is_empty() || !scan.failures.is_empty() || !scan.fenced.is_empty() {
            let report = self.startup_incomplete(
                &scan.failures,
                &scan.out_of_step,
                &scan.fenced,
                scan.first_reason(),
            );
            return Err(
                if scan.views_stalled.is_some() || scan.registry_unavailable {
                    StartupReport::Incomplete(format!(
                        "{}{report}",
                        instance::UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX
                    ))
                } else {
                    self.reported_startup_panes(report, &scan)
                },
            );
        }
        if let Some(hold) = &scan.views_stalled {
            return Err(StartupReport::Incomplete(views_incomplete(hold)));
        }
        if scan.registry_unavailable {
            return Err(StartupReport::Incomplete(format!(
                "recovery-incomplete: saved panes reconnected, but your projects and channels could not be restored because {REGISTRY_UNREAD}. This window remains available with its own saved layout.",
            )));
        }
        Ok(None)
    }

    fn startup_scan(&self) -> Scan {
        // A native window opens independently of the observer/SeedView task.
        // Wait only for the active/visible scope's admission boundary before
        // judging visible panes; background and historical scopes admit and
        // reconnect asynchronously without holding `ready`.
        // A daemon whose registry cannot open never admits them; the panes
        // are still qualified from their own records, and the shared
        // workspace is then reported as not restored.
        let views_hold = self.shared_views_active_scope_hold_detail();
        let registry_unavailable = self.shared_views.registry_unavailable && views_hold.is_some();
        let views_hold = views_hold.filter(|_| !registry_unavailable);
        // Pause stall expiration while ConnectedReopening holds workspace writes.
        let views_stalled = views_hold
            .as_ref()
            .filter(|_| {
                !self.workspace_write_held()
                    && self
                        .startup_gate
                        .views_unready
                        .is_some_and(|since| since.elapsed() >= retries::RETRY_WINDOW)
            })
            .map(|(scope, reason)| self.scope_hold_diagnostic(scope.as_ref(), reason));
        let views_pending = views_hold.is_some();
        let admission = views_pending && views_stalled.is_none();
        let visible = self.startup_visible_cards();
        let mut panes = Vec::new();
        let mut failures = Vec::new();
        let mut out_of_step = Vec::new();
        let mut fenced = Vec::new();
        let mut reasons = Vec::new();
        for card in self.durable.cards.iter().filter(|card| {
            card.existence.is_open()
                && visible
                    .as_ref()
                    .is_none_or(|visible| visible.contains(&card.id))
        }) {
            if self.shared_views.quarantined.contains(&card.id) {
                fenced.push(card.id);
                continue;
            }
            if let CardKind::Terminal(session) = &card.kind {
                if terminal_ended(session) || self.saved_terminal_ready(card.id) {
                    continue;
                }
                if self.saved_terminal_unavailable(card.id) {
                    match self.startup_attach_exhausted(card.id) {
                        Some(reason) => {
                            failures.push(card.id);
                            reasons.push((card.id, reason.to_owned()));
                        }
                        None => panes.push(card.id),
                    }
                    continue;
                }
                match self.cards.get(&card.id) {
                    Some(CardRuntime::Terminal(surface)) => {
                        match terminal_surface_ready(session, surface) {
                            Ok(true) => {}
                            Ok(false) => panes.push(card.id),
                            // Its record can still follow the registry to
                            // the attachment, so it is given the window.
                            Err(Unready::Mismatch { .. }) => {
                                match self.startup_attach_exhausted(card.id) {
                                    Some(reason) => {
                                        out_of_step.push(card.id);
                                        reasons.push((card.id, reason.to_owned()));
                                    }
                                    None => panes.push(card.id),
                                }
                            }
                            Err(Unready::Failed(reason)) => {
                                failures.push(card.id);
                                reasons.push((card.id, reason));
                            }
                        }
                    }
                    Some(CardRuntime::Loading) | None
                        if !self.terminal_start_in_flight(card.id)
                            && self.startup_terminal_is_absent(card.id, session) => {}
                    Some(CardRuntime::Loading) if !self.terminal_start_in_flight(card.id) => {
                        if let Some(reason) = self.startup_attach_exhausted(card.id) {
                            failures.push(card.id);
                            reasons.push((card.id, reason.to_owned()));
                        } else {
                            panes.push(card.id);
                        }
                    }
                    Some(CardRuntime::Loading) | None => panes.push(card.id),
                    Some(CardRuntime::Failed(failure)) => {
                        failures.push(card.id);
                        reasons.push((card.id, failure.message().to_owned()));
                    }
                    Some(CardRuntime::Completed) => {
                        failures.push(card.id);
                        reasons.push((card.id, "it ended while it was reconnecting".into()));
                    }
                    Some(_) => {
                        failures.push(card.id);
                        reasons.push((card.id, "its pane no longer holds a terminal".into()));
                    }
                }
                continue;
            }
            let CardKind::Chat(session) = &card.kind else {
                continue;
            };
            if session.is_unstarted() || self.retained_startup_draft(card.id) {
                continue;
            }
            if self.chat_awaiting_admission(card.id) && (views_pending || !panes.is_empty()) {
                if let Some(hold) = &views_stalled {
                    failures.push(card.id);
                    reasons.push((card.id, hold.clone()));
                }
                continue;
            }
            if self.chat_start_pending(card.id) {
                panes.push(card.id);
                continue;
            }
            match self.cards.get(&card.id) {
                Some(CardRuntime::Chat(runtime)) => match runtime.restored_pane_ready() {
                    Ok(true) => {}
                    Ok(false) => panes.push(card.id),
                    Err(reason) => {
                        failures.push(card.id);
                        reasons.push((card.id, reason));
                    }
                },
                Some(CardRuntime::Loading) | None => panes.push(card.id),
                Some(CardRuntime::Failed(failure)) => {
                    failures.push(card.id);
                    reasons.push((card.id, failure.message().to_owned()));
                }
                Some(_) => {
                    failures.push(card.id);
                    reasons.push((card.id, "its pane no longer holds its chat".into()));
                }
            }
        }
        Scan {
            admission,
            panes,
            failures,
            out_of_step,
            fenced,
            reasons,
            views_stalled,
            registry_unavailable,
        }
    }

    /// The report for panes that will not settle by waiting, named as their
    /// tabs are, with the first reason any of them gave.
    fn startup_incomplete(
        &self,
        failures: &[CardId],
        out_of_step: &[CardId],
        fenced: &[CardId],
        reason: Option<&String>,
    ) -> String {
        let sentences = self.startup_unsettled_sentences(failures, out_of_step, fenced);
        let detail = startup_details(reason);
        format!(
            "{sentences} Nothing was closed or restarted, and this window remains available.{detail}"
        )
    }

    /// What is true of each kind of unsettled pane, since opening one does
    /// different things: a failed pane says why and what can be done, a held
    /// one says what it waits for, and an out-of-step one is already working.
    fn startup_unsettled_sentences(
        &self,
        failures: &[CardId],
        out_of_step: &[CardId],
        fenced: &[CardId],
    ) -> String {
        let (needs_registry, failed): (Vec<_>, Vec<_>) = failures
            .iter()
            .copied()
            .partition(|card| self.startup_pane_needs_registry(*card));
        let mut sentences = Vec::new();
        if !failed.is_empty() {
            let them = pronoun(failed.len());
            sentences.push(format!(
                "{} could not reconnect: {}. Open {them} to see why and what to do next.",
                saved_panes(failed.len()),
                self.startup_pane_names(&failed),
            ));
        }
        if self.shared_views.registry_unavailable {
            if !needs_registry.is_empty() {
                sentences.push(format!(
                    "{} cannot reopen until your projects can load: {}.",
                    saved_panes(needs_registry.len()),
                    self.startup_pane_names(&needs_registry),
                ));
            }
        } else {
            sentences.extend(self.startup_held_sentences(&needs_registry));
        }
        if !out_of_step.is_empty() {
            let them = pronoun(out_of_step.len());
            sentences.push(format!(
                "{} reconnected and can be used in this window, but your channels still list {them} under a different background service: {}.",
                saved_panes(out_of_step.len()),
                self.startup_pane_names(out_of_step),
            ));
        }
        if !fenced.is_empty() {
            let (they, them) = match fenced.len() {
                1 => ("it stays", "it"),
                _ => ("they stay", "them"),
            };
            sentences.push(format!(
                "{} can't reconnect because cagents can't confirm that the saved session is the one the agent is running now, so {they} as saved: {}. Close {them} when you no longer need {them}; other panes work normally.",
                saved_panes(fenced.len()),
                self.startup_pane_names(fenced),
            ));
        }
        if self.shared_views.registry_unavailable {
            sentences.push(format!(
                "Your projects and channels could not be restored because {REGISTRY_UNREAD}."
            ));
        }
        sentences.join(" ")
    }

    /// What held panes wait for and what happens when it comes. Nothing is
    /// asked of the reader: projecting a view admits its chats whether or not
    /// they are open, and releases its terminals to attach once opened.
    fn startup_held_sentences(&self, held: &[CardId]) -> Vec<String> {
        let (chats, terminals): (Vec<_>, Vec<_>) = held
            .iter()
            .copied()
            .partition(|card| self.chat_awaiting_admission(*card));
        let mut sentences = Vec::new();
        if !terminals.is_empty() {
            let reconnects = match terminals.len() {
                1 => "it reconnects when you open it",
                _ => "each reconnects when you open it",
            };
            sentences.push(format!(
                "{} {} waiting for your projects to load: {}. Nothing is needed from you now; once they have loaded, {reconnects}.",
                saved_panes(terminals.len()),
                is_or_are(terminals.len()),
                self.startup_pane_names(&terminals),
            ));
        }
        if !chats.is_empty() {
            let (reopens, them) = match chats.len() {
                1 => ("It reopens on its own", "it"),
                _ => ("They reopen on their own", "them"),
            };
            sentences.push(format!(
                "{} {} waiting for your projects to load: {}. {reopens} once they have loaded; until then, opening {them} shows any unsent text.",
                saved_panes(chats.len()),
                is_or_are(chats.len()),
                self.startup_pane_names(&chats),
            ));
        }
        sentences
    }

    /// Whether `card` can do nothing until the registry answers: a shared chat
    /// it has not admitted, or a terminal whose start is held for it with no
    /// attempt under way.
    fn startup_pane_needs_registry(&self, card: CardId) -> bool {
        self.chat_awaiting_admission(card)
            || (matches!(self.cards.get(&card), Some(CardRuntime::Loading) | None)
                && !self.terminal_start_in_flight(card)
                && !self.terminal_retry_pending(card)
                && self.terminal_start_held(card, false))
    }

    /// Whether `card` is waiting for a registry that may yet answer, rather
    /// than one the daemon has said it cannot give.
    pub(in crate::app) fn startup_pane_held(&self, card: CardId) -> bool {
        !self.shared_views.registry_unavailable && self.startup_pane_needs_registry(card)
    }

    /// The panes still waiting when the time ran out: `lapsed` for those with
    /// something under way, and what a held pane waits for otherwise.
    fn startup_waiting_sentences(&self, panes: &[CardId], lapsed: String) -> String {
        let (held, attempting): (Vec<_>, Vec<_>) = panes
            .iter()
            .copied()
            .partition(|card| self.startup_pane_held(*card));
        let mut sentences = Vec::new();
        if !attempting.is_empty() {
            sentences.push(format!(
                "{} {lapsed}: {}. {}.",
                saved_panes(attempting.len()),
                self.startup_pane_names(&attempting),
                they_stay(attempting.len()),
            ));
        }
        sentences.extend(self.startup_held_sentences(&held));
        if attempting.is_empty() {
            sentences.push("This window remains available.".to_owned());
        }
        sentences.join(" ")
    }

    /// Why the gate was still waiting when its time ran out, as a report's
    /// last sentence: what holds the active view, or else the first pane's reason.
    fn startup_waiting_details(&self, pending: &Pending) -> String {
        let hold = self
            .shared_views_active_scope_hold_detail()
            .filter(|_| !self.shared_views.registry_unavailable)
            .map(|(scope, reason)| self.scope_hold_diagnostic(scope.as_ref(), reason));
        let reason = hold.or_else(|| {
            pending
                .panes
                .first()
                .map(|card| self.startup_waiting_reason(*card))
        });
        startup_details(reason.as_ref())
    }

    /// Panes that had already stopped waiting when the time ran out, as a
    /// sentence following a report about the ones still waiting.
    fn startup_settled_alongside(&self, scan: &Scan) -> String {
        if scan.failures.is_empty() && scan.out_of_step.is_empty() && scan.fenced.is_empty() {
            return String::new();
        }
        format!(
            " {}",
            self.startup_unsettled_sentences(&scan.failures, &scan.out_of_step, &scan.fenced)
        )
    }

    fn startup_waiting_reason(&self, card: CardId) -> String {
        let Some(CardKind::Terminal(session)) = self.card_state(card).map(|state| &state.kind)
        else {
            return "it was still reconnecting".to_owned();
        };
        match self.cards.get(&card) {
            Some(CardRuntime::Terminal(surface)) => {
                match terminal_surface_ready(session, surface) {
                    Ok(true) | Ok(false) => "its connection was still attaching".to_owned(),
                    Err(Unready::Failed(reason)) => reason,
                    Err(Unready::Mismatch { .. }) => self
                        .startup_terminal_latest(card)
                        .unwrap_or("its record names a different background service")
                        .to_owned(),
                }
            }
            _ if self.terminal_start_in_flight(card) => "it was still reconnecting".to_owned(),
            _ => self
                .startup_terminal_latest(card)
                .unwrap_or(if self.saved_terminal_current(card).is_some() {
                    "its saved terminal was still being checked"
                } else {
                    "it was still waiting to reconnect"
                })
                .to_owned(),
        }
    }

    /// Records why each saved terminal the gate is waiting on, with nothing
    /// in flight to settle it, is still waiting: it is held back from
    /// attaching, or attached under a different terminal service than its
    /// record names. Each is reported once that has lasted its window.
    fn observe_unsettled_terminals(&mut self) {
        let views_hold = self
            .shared_views_active_scope_hold()
            .filter(|_| !self.shared_views.registry_unavailable);
        // Pause and reset timers while ConnectedReopening holds workspace writes,
        // or once the active scope is admitted.
        if self.workspace_write_held() {
            self.startup_gate.reset_views_unready();
        } else if views_hold.is_none() {
            self.startup_gate.views_unready = None;
        } else {
            self.startup_gate
                .views_unready
                .get_or_insert_with(Instant::now);
        }
        let mut unsettled = Vec::new();
        let mut settled = Vec::new();
        let mut attached_now = Vec::new();
        let mut views_ready = None;
        for card in &self.durable.cards {
            let CardKind::Terminal(session) = &card.kind else {
                continue;
            };
            settled.push(card.id);
            if !card.existence.is_open()
                || terminal_ended(session)
                || self.saved_terminal_current(card.id).is_some()
                || self.terminal_start_in_flight(card.id)
            {
                continue;
            }
            match self.cards.get(&card.id) {
                Some(CardRuntime::Terminal(surface)) => {
                    attached_now.push(card.id);
                    if let Err(Unready::Mismatch { attached }) =
                        terminal_surface_ready(session, surface)
                    {
                        let edit_pending = self.shared_views.has_pending_update(card.id);
                        let registry = self
                            .workspace_model
                            .views
                            .iter()
                            .flat_map(|view| &view.panes)
                            .find(|pane| pane.id == card.id)
                            .and_then(|pane| match &pane.kind {
                                CardKind::Terminal(registered) => {
                                    registered.continuity.live_proof()
                                }
                                _ => None,
                            });
                        let detail = format!(
                            "attached {attached:?}, saved {:?}, registry {registry:?}, edit pending {edit_pending}",
                            session.continuity.live_proof()
                        );
                        settled.pop();
                        unsettled.push((
                            card.id,
                            session.id,
                            "this window's record of it names a different background service than the one it is attached to",
                            detail,
                        ));
                    }
                }
                Some(CardRuntime::Loading)
                    if !self.startup_terminal_is_absent(card.id, session) =>
                {
                    if let Some(hold) = self
                        .shared_terminal_attach_hold(card.id, session, &mut views_ready)
                        .or_else(|| self.restored_attach_hold(card.id, session, &mut views_ready))
                    {
                        settled.pop();
                        unsettled.push((card.id, session.id, hold, String::new()));
                    }
                }
                _ => {}
            }
        }
        for card in settled {
            self.startup_terminal_settled(card);
        }
        // A refusal before this attach says nothing about the pane now.
        for card in attached_now {
            self.startup_terminal_attempt_settled(card);
        }
        for (card, terminal, reason, detail) in unsettled {
            self.startup_terminal_unsettled(card, terminal, reason, &detail);
        }
    }

    /// Qualification attaches retained owners without waking their offscreen
    /// rendering surface or replaying a terminal launch recipe.
    ///
    /// Uses per-scope admission so healthy scopes qualify and attach
    /// immediately (prioritizing visible panes first) without waiting on an
    /// unrelated background scope.
    pub(super) fn qualify_startup_terminals(&mut self) -> Task<Message> {
        let visible = self.startup_visible_cards();
        let mut all_views_admitted = None;
        let mut inspections = Vec::new();
        let mut visible_attaches = Vec::new();
        let mut background_attaches = Vec::new();
        for card in &self.durable.cards {
            let CardKind::Terminal(session) = &card.kind else {
                continue;
            };
            if !card.existence.is_open()
                || terminal_ended(session)
                || self.startup_terminal_is_absent(card.id, session)
                || self.terminal_start_in_flight(card.id)
                || !self.startup_attach_may_retry(card.id)
            {
                continue;
            }
            // Until its own scope is admitted, a shared pane's descriptor is a
            // cache that opening the card would not attach either.
            if self.shared_views.attached.contains(&card.id)
                && !self.card_scope_admitted(card.id, &mut all_views_admitted)
            {
                continue;
            }
            // A saved pane is checked again the way Reconnect checks it.
            if self.saved_terminal_unavailable(card.id) {
                inspections.push(card.id);
            } else if matches!(self.cards.get(&card.id), Some(CardRuntime::Loading))
                && self.saved_terminal_current(card.id).is_none()
                && !self
                    .terminal_adoption
                    .restored_agent_attaches
                    .contains(&card.id)
            {
                let is_visible = visible
                    .as_ref()
                    .is_none_or(|visible| visible.contains(&card.id));
                if is_visible {
                    visible_attaches.push(card.id);
                } else {
                    background_attaches.push(card.id);
                }
            }
        }
        let retrying = !inspections.is_empty()
            || visible_attaches
                .iter()
                .chain(background_attaches.iter())
                .any(|&id| self.startup_terminal_latest(id).is_some());
        if retrying {
            self.recovery_inventory.invalidate();
        }
        for id in visible_attaches.into_iter().chain(background_attaches) {
            self.terminal_adoption.restored_agent_attaches.push_back(id);
        }
        let mut tasks = inspections
            .into_iter()
            .map(|card| self.inspect_saved_terminal(card))
            .collect::<Vec<_>>();
        tasks.push(self.attach_next_restored_agent());
        Task::batch(tasks)
    }

    pub(super) fn begin_startup_gate(&mut self) -> Task<Message> {
        if !instance::ui_launch_handshake_requested() {
            instance::finish_window_restore();
            // Nothing launched this window to verify a restore; the sweep's
            // own checks still keep every channel holding a card or session.
            self.allow_empty_channel_sweep();
            return report(Ok(None));
        }
        self.startup_gate.retire_inspections();
        self.startup_gate.warned = false;
        self.startup_gate.opened = Some(Instant::now());
        let count = self.startup_conversation_count();
        self.startup_gate.budget = Some(launcher_budget(count));
        let attach = self.qualify_startup_terminals();
        let progress = cosmic::task::future(async move {
            match tokio::task::spawn_blocking(move || instance::report_ui_recovery_progress(count))
                .await
            {
                Ok(Ok(())) => Message::VerifyStartupPanes,
                Ok(Err(error)) => Message::StartupReported(Err(error.to_string())),
                Err(error) => Message::StartupReported(Err(error.to_string())),
            }
        });
        Task::batch([progress, attach])
    }

    pub(super) fn verify_startup_gate(&mut self) -> Task<Message> {
        if self.startup_gate.reported
            || self.startup_gate.saving
            || self.startup_gate.opened.is_none()
        {
            return Task::none();
        }
        self.observe_unsettled_terminals();
        match self.inspect_startup_panes() {
            Err(reason) => self.finish_startup_still_loading(reason),
            Ok(Some(pending)) => {
                let now = Instant::now();
                self.retire_stale_observation(Some(&pending));
                let write_held = self.workspace_write_held();
                let gate = &mut self.startup_gate;
                let resumed = gate.settled.take().is_some();
                if resumed || gate.pending.as_ref() != Some(&pending) {
                    gate.progressed = (!write_held).then_some(now);
                    // An answer to another set, even one this set returns to,
                    // describes owners and refusals that have since changed.
                    gate.inspecting = None;
                    gate.pending = Some(pending);
                } else if !write_held {
                    gate.progressed.get_or_insert(now);
                }
                // The inventory budget remains an absolute cap, even while the
                // daemon reports that it is still restoring.
                if self.startup_budget_spent(now) {
                    let reason =
                        self.reconnecting_report(self.startup_gate.pending.as_ref().unwrap());
                    let report = self.finish_startup_at_deadline(reason);
                    // A daemon still restoring says itself when it is done.
                    self.startup_gate.awaits_loading = self.startup_gate.late_restore.is_none();
                    return report;
                }
                let gate = &self.startup_gate;
                // Do not let the 15s pane-stall fast path preempt the 30s
                // active-scope admission window when waiting solely on view
                // admission, and never fire while ConnectedReopening holds writes.
                let stall_bound = if gate
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.panes.is_empty())
                {
                    NO_PROGRESS.max(retries::RETRY_WINDOW)
                } else {
                    NO_PROGRESS
                };
                if !self.workspace_write_held()
                    && gate
                        .daemon
                        .as_ref()
                        .is_some_and(|observed| observed.daemon.state == StartupState::Ready)
                    && gate
                        .progressed
                        .is_some_and(|progressed| now.duration_since(progressed) >= stall_bound)
                {
                    let reason = self.stalled_report(gate.pending.as_ref().unwrap());
                    return self.finish_startup_still_loading(reason);
                }
                let attach = self.qualify_startup_terminals();
                Task::batch([attach, poll(), self.inspect_daemon_startup()])
            }
            Ok(None) => {
                // Kick off asynchronous background qualification for admitted
                // offscreen terminals even when the visible scope is ready.
                let attach = self.qualify_startup_terminals();
                let now = Instant::now();
                match self.settled_verdict(now) {
                    Settled::Save => {}
                    Settled::Wait => {
                        return Task::batch([attach, poll(), self.inspect_daemon_startup()]);
                    }
                    Settled::Report(reason) => {
                        return Task::batch([
                            attach,
                            self.finish_startup_at_deadline(StartupReport::Incomplete(reason)),
                        ]);
                    }
                }
                self.startup_gate.retire_inspections();
                self.startup_gate.saving = true;
                self.persist();
                let save = self.capture_workspace_save();
                Task::batch([
                    attach,
                    cosmic::task::future(async move {
                        let (settings, workspace) = flush_workspace(save).await;
                        Message::StartupPanesSaved(settings, workspace)
                    }),
                ])
            }
        }
    }

    /// A terminal can attach while the daemon keeps its original owners, so
    /// panes that all settled do not prove the update recovered them: the
    /// gate saves once the daemon reports Ready for exactly these owners, or
    /// cannot be reached before it has answered at all. A Retained answer was
    /// reported when it arrived.
    fn settled_verdict(&mut self, now: Instant) -> Settled {
        self.retire_stale_observation(None);
        let gate = &mut self.startup_gate;
        if gate.settled.is_none() {
            // Answers, failed ones included, belong to the phase that asked.
            gate.settled = Some(now);
            gate.asked = None;
            gate.unavailable = false;
            gate.answered = false;
            gate.mismatched = false;
            gate.inspecting = None;
            gate.pending = None;
            gate.progressed = Some(now);
        }
        let gate = &self.startup_gate;
        // All panes may have settled since the daemon's last answer. Its
        // known restore still holds verification until it answers Ready.
        if let Some(progress) = self.current_restore() {
            return if self.startup_budget_spent(now) {
                Settled::Report(restoring_reason(progress.awaiting))
            } else {
                Settled::Wait
            };
        }
        match gate.daemon.as_ref().map(|observed| &observed.daemon.state) {
            Some(StartupState::Ready) => Settled::Save,
            // Retained is reported, and the gate retired, when it arrives.
            Some(StartupState::Restoring { .. } | StartupState::Retained { .. }) => Settled::Wait,
            // An answer this phase gave was dropped when its owners changed,
            // or the daemon that answered is not these owners'. Neither is
            // silence, and a later failed inspection does not undo it, so
            // the gate waits for a current answer.
            None if gate.answered || gate.mismatched => {
                if self.startup_budget_spent(now) {
                    Settled::Report(unconfirmed_reason())
                } else {
                    Settled::Wait
                }
            }
            None if gate.unavailable => Settled::Save,
            None => {
                let answer_overdue = gate
                    .asked
                    .is_some_and(|asked| now.duration_since(asked) >= SETTLED_ANSWER_BOUND);
                // An earlier phase's worker can hold the one slot for its own
                // bound before this phase may ask. The inventory budget caps
                // this wait like the others.
                let past_backstop = gate
                    .settled
                    .is_some_and(|settled| now.duration_since(settled) >= SETTLED_ANSWER_BOUND * 2);
                if answer_overdue || past_backstop || self.startup_budget_spent(now) {
                    Settled::Save
                } else {
                    Settled::Wait
                }
            }
        }
    }

    fn startup_budget_spent(&self, now: Instant) -> bool {
        let budget = self
            .startup_gate
            .budget
            .unwrap_or_else(|| launcher_budget(self.startup_conversation_count()));
        now.duration_since(self.startup_gate.opened.unwrap()) >= budget
    }

    /// The panes named as their tabs are, on one bounded line.
    fn startup_pane_names(&self, panes: &[CardId]) -> String {
        let mut names = panes
            .iter()
            .take(NAMED_PANES)
            .map(|card| {
                let title = self
                    .card_state(*card)
                    .map_or(Cow::Borrowed("Untitled"), |state| {
                        self.repository_chrome(state)
                    });
                // Shortened, a title still ends in the number its tab shows.
                let number = self
                    .card_chrome
                    .get(card)
                    .and_then(|chrome| chrome.number_suffix.as_deref())
                    .filter(|number| title.ends_with(*number))
                    .unwrap_or_default();
                let named = pane_title(&title[..title.len() - number.len()]);
                format!("\u{201c}{named}{number}\u{201d}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        if panes.len() > NAMED_PANES {
            names.push_str(&format!(" and {} more", panes.len() - NAMED_PANES));
        }
        names
    }

    #[cfg(test)]
    pub(super) fn reconnecting_reason(&self, pending: &Pending) -> String {
        self.reconnecting_report(pending).message().to_owned()
    }

    fn reconnecting_report(&self, pending: &Pending) -> StartupReport {
        let detail = self.startup_waiting_details(pending);
        let scan = self.startup_scan();
        let settled = self.startup_settled_alongside(&scan);
        if pending.panes.is_empty() {
            return StartupReport::Incomplete(format!(
                "recovery-incomplete: this window's projects did not finish loading in time. The window and its saved panes remain available.{settled} The update has not been verified.{detail}"
            ));
        }
        let waiting =
            self.startup_waiting_sentences(&pending.panes, "did not reconnect in time".into());
        self.pane_timeout_report(format!("{waiting}{settled}{detail}"), &scan)
    }

    fn stalled_report(&self, pending: &Pending) -> StartupReport {
        let detail = self.startup_waiting_details(pending);
        let scan = self.startup_scan();
        let settled = self.startup_settled_alongside(&scan);
        if pending.panes.is_empty() {
            return StartupReport::Incomplete(format!(
                "recovery-incomplete: this window's projects made no progress loading for {} seconds. The window and its saved panes remain available.{settled} The update has not been verified.{detail}",
                NO_PROGRESS.as_secs()
            ));
        }
        let waiting = self.startup_waiting_sentences(
            &pending.panes,
            format!(
                "made no progress reconnecting for {} seconds",
                NO_PROGRESS.as_secs()
            ),
        );
        self.pane_timeout_report(format!("{waiting}{settled}{detail}"), &scan)
    }

    fn pane_timeout_report(&self, notes: String, scan: &Scan) -> StartupReport {
        if let Some((scope, reason)) = self.shared_views_active_scope_hold_detail() {
            if self.shared_views.registry_unavailable {
                return StartupReport::Incomplete(format!(
                    "recovery-incomplete: your projects and channels could not be restored because {REGISTRY_UNREAD}. {notes}"
                ));
            }
            if !self.workspace_write_held()
                && self
                    .startup_gate
                    .views_unready
                    .is_some_and(|since| since.elapsed() >= retries::RETRY_WINDOW)
            {
                let hold = self.scope_hold_diagnostic(scope.as_ref(), reason);
                return StartupReport::Incomplete(format!("{} {notes}", views_incomplete(&hold)));
            }
        }
        self.reported_startup_panes(notes, scan)
    }

    fn reported_startup_panes(&self, message: String, scan: &Scan) -> StartupReport {
        let panes = [
            (&scan.panes, PaneConcern::Reconnecting),
            (&scan.failures, PaneConcern::Refused),
            (&scan.out_of_step, PaneConcern::DifferentOwner),
            (&scan.fenced, PaneConcern::Unverified),
        ]
        .into_iter()
        .flat_map(|(cards, concern)| cards.iter().map(move |card| (*card, concern)))
        .filter_map(|(card, concern)| {
            let source = SavedPaneSource::of(&self.card_state(card)?.kind);
            let reason = scan
                .reasons
                .iter()
                .find(|(id, _)| *id == card)
                .map(|(_, reason)| reason.clone());
            Some(ReportedPane {
                card,
                source,
                concern,
                reason,
            })
        })
        .collect();
        StartupReport::PaneNotes(PaneNotes { message, panes })
    }

    fn retire_stale_observation(&mut self, pending: Option<&Pending>) {
        let current = self
            .startup_gate
            .daemon
            .as_ref()
            .is_none_or(|observed| self.startup_observation_current(observed, pending));
        if !current {
            self.startup_gate.daemon = None;
        }
        if self.current_restore().is_none() {
            self.startup_gate.restoring = None;
        }
    }

    /// Asks the daemon off the UI thread, at most one request at a time. A
    /// refused pane looks the same whether its daemon is still restoring or
    /// has already given up; only the daemon can tell them apart.
    fn inspect_daemon_startup(&mut self) -> Task<Message> {
        let Some(context) = self.reserve_startup_inspection() else {
            return Task::none();
        };
        inspection_task(context, || {
            // Never start a daemon merely to ask it, on this computer or on
            // the window's device; the panes' own attaches decide whether
            // this window needs one.
            let socket = crate::terminal::existing_daemon_socket_path()
                .map_err(|error| error.to_string())?;
            read_startup_state(socket)
        })
    }

    fn reserve_startup_inspection(&mut self) -> Option<InspectionContext> {
        let owners = self.startup_connected_owners();
        let gate = &mut self.startup_gate;
        if gate.outstanding.is_some()
            || gate
                .inspected
                .is_some_and(|inspected| inspected.elapsed() < INSPECT_EVERY)
        {
            return None;
        }
        let (Some(opened), Some(ticket)) = (gate.opened, gate.next_inspection.checked_add(1))
        else {
            return None;
        };
        // A waiting gate records what it waits for; a settled one has nothing.
        if gate.pending.is_none() && gate.settled.is_none() {
            return None;
        }
        if gate.settled.is_some() && gate.asked.is_none() {
            gate.asked = Some(Instant::now());
        }
        let pending = gate.pending.clone();
        let context = InspectionContext {
            ticket,
            opened,
            pending,
            owners,
        };
        gate.next_inspection = ticket;
        gate.outstanding = Some(ticket);
        gate.inspecting = Some(context.clone());
        gate.inspected = Some(Instant::now());
        Some(context)
    }

    pub(super) fn startup_state_inspected(&mut self, inspection: Inspection) -> Task<Message> {
        if self.startup_gate.outstanding != Some(inspection.context.ticket) {
            return Task::none();
        }
        self.startup_gate.outstanding = None;
        if self.startup_gate.reported {
            // A pre-report request still owned the worker slot at the deadline.
            // Release it before starting the separately owned follow-up.
            return self
                .startup_gate
                .late_restore
                .clone()
                .map_or_else(Task::none, inspect_late_restore);
        }
        if self.startup_gate.saving || self.startup_gate.opened != Some(inspection.context.opened) {
            return Task::none();
        }
        // A newer Ready ends the confirmed restore for this daemon even if
        // the pane inventory changed. Only an exact current inspection can
        // use that answer to verify the panes.
        if let Ok(observed) = &inspection.outcome
            && observed.state == StartupState::Ready
            && self.current_restore().is_some_and(|progress| {
                progress.owner.proof == observed.proof && progress.owner.socket == observed.socket
            })
        {
            self.startup_gate.restoring = None;
            if self.startup_gate.daemon.as_ref().is_some_and(|previous| {
                matches!(previous.daemon.state, StartupState::Restoring { .. })
            }) {
                self.startup_gate.daemon = None;
            }
        }
        if self.startup_gate.inspecting.as_ref() != Some(&inspection.context) {
            return Task::none();
        }
        self.startup_gate.inspecting = None;
        // Its restoring is why panes are refused, so that time does not count
        // against them, however late this answer found them already reported.
        if matches!(&inspection.outcome, Ok(observation)
            if matches!(observation.state, StartupState::Restoring { .. }))
        {
            self.recovery_inventory.invalidate();
            self.startup_gate.retries.restart_windows();
            self.startup_gate.views_unready = None;
        }
        match self.inspect_startup_panes() {
            Err(reason) => return self.finish_startup_still_loading(reason),
            Ok(pending) if pending == inspection.context.pending => {}
            // Every inspection is issued beside the gate's own rescheduled
            // check, which records this move, settled panes included; starting
            // another here would add a poll loop for each such inspection.
            Ok(_) => return Task::none(),
        }
        let now = Instant::now();
        self.startup_gate.inspected = Some(now);
        let observed = match inspection.outcome {
            Ok(daemon) => {
                let observed = Observed {
                    context: inspection.context,
                    daemon,
                };
                // Whatever it answered, the daemon was reachable.
                self.startup_gate.unavailable = false;
                if !self.startup_observation_current(&observed, observed.context.pending.as_ref()) {
                    self.startup_gate.mismatched = true;
                    return Task::none();
                }
                self.startup_gate.mismatched = false;
                self.startup_gate.answered = true;
                self.startup_gate.restoring = match observed.daemon.state {
                    StartupState::Restoring { awaiting } => Some(RestoreProgress {
                        owner: LateRestore {
                            socket: observed.daemon.socket.clone(),
                            proof: observed.daemon.proof.clone(),
                            connected_cards: observed
                                .context
                                .owners
                                .iter()
                                .map(|(card, _)| *card)
                                .collect(),
                            last_answer: now,
                        },
                        awaiting,
                    }),
                    StartupState::Ready | StartupState::Retained { .. } => None,
                };
                Some(observed)
            }
            Err(error) => {
                if !self.startup_gate.warned {
                    tracing::warn!(%error, "background service startup state is unavailable");
                    self.startup_gate.warned = true;
                }
                self.startup_gate.unavailable = true;
                None
            }
        };
        // Only time the daemon reports as ready counts against the panes:
        // while it restores, or cannot answer, they are not expected to move,
        // and its finishing a restore is progress in its own right.
        let gate = &mut self.startup_gate;
        let same_ready_owner = matches!((&gate.daemon, &observed), (Some(old), Some(new))
            if new.daemon.state == StartupState::Ready
                && old.daemon.state == new.daemon.state
                && old.daemon.proof == new.daemon.proof
                && old.daemon.socket == new.daemon.socket);
        if !same_ready_owner {
            gate.progressed = Some(now);
        }
        gate.daemon = observed;
        let Some(Observed {
            daemon:
                Observation {
                    state: StartupState::Retained { detail },
                    ..
                },
            ..
        }) = &gate.daemon
        else {
            return Task::none();
        };
        let reason = retained_reason(detail);
        let notice = retained_notice(detail);
        self.startup_gate.retained = true;
        self.report_startup_notice(Err(reason), notice)
    }

    fn startup_observation_current(&self, observed: &Observed, pending: Option<&Pending>) -> bool {
        if self.startup_gate.opened != Some(observed.context.opened)
            || observed.context.pending.as_ref() != pending
            || !observed.daemon.proof.is_complete()
            || self.startup_inspection_endpoint().as_ref() != Some(&observed.daemon.socket)
        {
            return false;
        }
        let owners = self.startup_connected_owners();
        observed.context.owners == owners
            && owners
                .iter()
                .all(|(_, proof)| proof == &observed.daemon.proof)
    }

    pub(super) fn startup_connected_owners(&self) -> Vec<(CardId, crate::model::HostSessionProof)> {
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| {
                let proof = match (&card.kind, self.cards.get(&card.id)) {
                    // A hibernated surface shows a detached snapshot but keeps
                    // its connection, so that says nothing about its owner.
                    (CardKind::Terminal(session), Some(CardRuntime::Terminal(surface)))
                        if !terminal_ended(session) && surface.terminal_id() == session.id =>
                    {
                        surface
                            .current_attachment()
                            .ok()
                            .flatten()
                            .filter(|proof| proof.is_complete())
                    }
                    (CardKind::Chat(_), Some(CardRuntime::Chat(runtime))) => {
                        runtime.startup_host_proof()
                    }
                    _ => None,
                };
                proof.map(|proof| (card.id, proof))
            })
            .collect()
    }

    fn startup_inspection_endpoint(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(endpoint) = &self.startup_gate.fixture_endpoint {
            // Pure gate fixtures have no ambient daemon/runtime dependency.
            // The actual inspection producer still uses the real connector.
            return Some(endpoint.clone());
        }
        crate::terminal::existing_daemon_socket_path().ok()
    }

    /// Answer the launcher by its deadline. The window can still learn the
    /// outcome of a restore already confirmed in progress for this owner.
    fn finish_startup_at_deadline(&mut self, report: StartupReport) -> Task<Message> {
        let Some(late) = self
            .current_restore()
            .map(|progress| progress.owner.clone())
        else {
            return self.finish_startup_with_notice(report);
        };
        let report = match report {
            StartupReport::PaneNotes(notes) => StartupReport::Incomplete(format!(
                "{}{}",
                instance::UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX,
                notes.message,
            )),
            report => report,
        };
        let followup = if self.startup_gate.outstanding.is_none() {
            inspect_late_restore(late.clone())
        } else {
            Task::none()
        };
        self.startup_gate.late_restore = Some(late);
        Task::batch([self.finish_startup_with_notice(report), followup])
    }

    fn current_restore(&self) -> Option<&RestoreProgress> {
        self.startup_gate
            .restoring
            .as_ref()
            .filter(|progress| self.restore_owner_current(&progress.owner))
    }

    fn restore_owner_current(&self, restore: &LateRestore) -> bool {
        if self.startup_inspection_endpoint().as_ref() != Some(&restore.socket) {
            return false;
        }
        let owners = self.startup_connected_owners();
        // New panes can attach to the same daemon while it restores. Losing
        // a connection that proved the original owner invalidates the answer.
        owners.iter().all(|(_, proof)| proof == &restore.proof)
            && owners
                .iter()
                .filter(|(card, _)| restore.connected_cards.contains(card))
                .count()
                == restore.connected_cards.len()
    }

    pub(super) fn late_restore_inspected(&mut self, inspection: LateInspection) -> Task<Message> {
        let mut restore = inspection.restore;
        if self.startup_gate.late_restore.as_ref() != Some(&restore) {
            return Task::none();
        }
        self.startup_gate.late_restore = None;
        if self.window_exit.update_prepared
            || self.window_exit.exit.is_some()
            || !self.restore_owner_current(&restore)
        {
            return Task::none();
        }
        match inspection.outcome {
            Ok(observed)
                if observed.socket == restore.socket && observed.proof == restore.proof =>
            {
                match observed.state {
                    StartupState::Restoring { .. } => restore.last_answer = Instant::now(),
                    StartupState::Ready => {
                        self.startup_gate.awaits_loading = true;
                        self.reconcile_startup_load_notice();
                        return Task::none();
                    }
                    StartupState::Retained { detail } => {
                        // Update the pane and the notice without answering the
                        // launch handshake a second time.
                        self.startup_gate.retained = true;
                        self.startup_gate.reported_notice = Some(retained_text(shown_device()));
                        self.resolve_notice(NoticeKey::StartupRecovery);
                        self.report_notice(
                            retained_notice(&detail).with_key(NoticeKey::StartupRecovery),
                        );
                        return Task::none();
                    }
                }
            }
            // Give the same owner time to answer a temporarily missed request.
            Err(_) if restore.last_answer.elapsed() < SETTLED_ANSWER_BOUND => {}
            _ => return Task::none(),
        }
        self.startup_gate.late_restore = Some(restore.clone());
        inspect_late_restore(restore)
    }

    fn finish_startup_with_notice(&mut self, outcome: StartupReport) -> Task<Message> {
        let (result, notice) = match outcome {
            StartupReport::PaneNotes(notes) => {
                let notice = self.startup_pane_notice(&notes);
                (Ok(Some(notes.message)), notice)
            }
            StartupReport::Incomplete(reason) => {
                let failed = self.startup_scan().failures;
                self.resolve_startup_covered_pane_notices(&failed);
                let notice = incomplete_notice(&reason);
                (Err(reason), notice)
            }
        };
        let task = self.report_startup_notice(result, notice);
        // The updater asks for a verdict on the update, but every launch
        // comes through here, most of them with no update at all.
        if let Some(shown) = &mut self.status {
            shown.message = shown.message.replace(NOT_VERIFIED, "");
        }
        task
    }

    /// Reports what this window inspects of itself, which can still finish.
    fn finish_startup_still_loading(&mut self, outcome: StartupReport) -> Task<Message> {
        let task = self.finish_startup_with_notice(outcome);
        self.startup_gate.awaits_loading = true;
        task
    }

    /// Withdraws the report that this window's projects or panes hadn't
    /// loaded once they have. Panes that turned out unable to reconnect are
    /// then named by a warning of their own.
    pub(super) fn reconcile_startup_load_notice(&mut self) {
        if !self.startup_gate.awaits_loading {
            return;
        }
        if !self.notice_stands(NoticeKey::StartupRecovery) {
            self.startup_gate.awaits_loading = false;
            return;
        }
        let unsettled = match self.inspect_startup_panes() {
            Ok(None) => None,
            Err(StartupReport::PaneNotes(notes)) => Some(notes),
            Ok(Some(_)) | Err(StartupReport::Incomplete(_)) => return,
        };
        self.startup_gate.awaits_loading = false;
        // Nothing here says it any more, so a failed update may.
        self.startup_gate.reported_notice = None;
        self.resolve_notice(NoticeKey::StartupRecovery);
        if let Some(notes) = unsettled {
            let notice = self.startup_pane_notice(&notes);
            self.report_notice(notice);
        }
    }

    /// Clears any per-pane startup failure notice that a startup recovery
    /// report now covers, so one failed pane does not leave two notices.
    fn resolve_startup_covered_pane_notices(&mut self, cards: &[CardId]) {
        for &card in cards {
            self.resolve_notice(NoticeKey::TerminalStart(card));
            self.resolve_notice(NoticeKey::Terminal(card, TerminalTopic::Runtime));
            self.resolve_notice(NoticeKey::PaneFailure(card));
        }
    }

    pub(super) fn startup_pane_notice_covers(&self, card: CardId) -> bool {
        self.notice_stands(NoticeKey::StartupPaneRecovery)
            && self
                .startup_gate
                .pane_notice
                .iter()
                .any(|pane| pane.card == card)
    }

    fn startup_pane_notice(&mut self, notes: &PaneNotes) -> TransientNotice {
        self.startup_gate.pane_notice.clone_from(&notes.panes);
        let cards: Vec<_> = notes.panes.iter().map(|pane| pane.card).collect();
        self.resolve_startup_covered_pane_notices(&cards);
        incomplete_notice(&notes.message).with_key(NoticeKey::StartupPaneRecovery)
    }

    pub(super) fn reconcile_startup_card_notice(&mut self, card: CardId) {
        self.reconcile_startup_load_notice();
        if self
            .startup_gate
            .pane_notice
            .iter()
            .any(|pane| pane.card == card)
        {
            self.reconcile_startup_pane_notice_for(Some(card));
        }
    }

    /// Once a pane qualifies or closes, remove it from the window's warning.
    /// The party that launched this window keeps its original verification result.
    pub(super) fn reconcile_startup_pane_notice(&mut self) {
        self.reconcile_startup_pane_notice_for(None);
    }

    fn reconcile_startup_pane_notice_for(&mut self, card: Option<CardId>) {
        if self.startup_gate.pane_notice.is_empty() {
            return;
        }
        let key = NoticeKey::StartupPaneRecovery;
        if !self.notice_stands(key.clone()) {
            self.startup_gate.pane_notice.clear();
            return;
        }
        let mut remaining = std::mem::take(&mut self.startup_gate.pane_notice);
        let previous_count = remaining.len();
        remaining.retain(|pane| {
            card.is_some_and(|card| card != pane.card) || self.startup_pane_still_unsettled(pane)
        });
        self.startup_gate.pane_notice = remaining;
        let remaining_count = self.startup_gate.pane_notice.len();
        if remaining_count == previous_count {
            return;
        }
        self.resolve_notice(key.clone());
        if remaining_count != 0 {
            let message = self.remaining_startup_pane_message();
            self.report_notice(incomplete_notice(&message).with_key(key));
        }
    }

    fn startup_pane_still_unsettled(&self, pane: &ReportedPane) -> bool {
        let card = pane.card;
        let Some(saved) = self.card_state(card) else {
            return false;
        };
        if !saved.existence.is_open() || !pane.source.still_names(&saved.kind) {
            return false;
        }
        if self.shared_views.quarantined.contains(&card) {
            return true;
        }
        // The gate inventories the whole workspace to decide when it can answer
        // the launcher. Once it has answered, only this saved pane can settle
        // its warning, independently of other panes or views.
        match &saved.kind {
            CardKind::Terminal(session) => {
                if terminal_ended(session) || self.saved_terminal_ready(card) {
                    return false;
                }
                match self.cards.get(&card) {
                    Some(CardRuntime::Terminal(surface)) => {
                        !matches!(terminal_surface_ready(session, surface), Ok(true))
                    }
                    Some(CardRuntime::Loading) | None => {
                        self.terminal_start_in_flight(card)
                            || !self.startup_terminal_is_absent(card, session)
                    }
                    _ => true,
                }
            }
            CardKind::Chat(session) => {
                !session.is_unstarted()
                    && !self.retained_startup_draft(card)
                    && (self.chat_awaiting_admission(card)
                        || self.chat_start_pending(card)
                        || !matches!(
                            self.cards.get(&card),
                            Some(CardRuntime::Chat(runtime))
                                if matches!(runtime.restored_pane_ready(), Ok(true))
                        ))
            }
            _ => false,
        }
    }

    fn remaining_startup_pane_message(&self) -> String {
        let remaining = &self.startup_gate.pane_notice;
        let mut sentences = Vec::new();
        let (held, attempting): (Vec<_>, Vec<_>) = remaining
            .iter()
            .partition(|pane| self.startup_pane_held(pane.card));
        let held = held.into_iter().map(|pane| pane.card).collect::<Vec<_>>();
        sentences.extend(self.startup_held_sentences(&held));
        for (concern, description) in [
            (PaneConcern::Reconnecting, "have yet to reconnect"),
            (PaneConcern::Refused, "could not reconnect"),
            (
                PaneConcern::DifferentOwner,
                "have yet to be confirmed by the background service",
            ),
            (PaneConcern::Unverified, "still need verification"),
        ] {
            let cards = attempting
                .iter()
                .filter(|pane| pane.concern == concern)
                .map(|pane| pane.card)
                .collect::<Vec<_>>();
            if !cards.is_empty() {
                let description = match (concern, cards.len()) {
                    (PaneConcern::Reconnecting, 1) => "has yet to reconnect",
                    (PaneConcern::DifferentOwner, 1) => {
                        "has yet to be confirmed by the background service"
                    }
                    (PaneConcern::Unverified, 1) => "still needs verification",
                    _ => description,
                };
                sentences.push(format!(
                    "{} {description}: {}.",
                    saved_panes(cards.len()),
                    self.startup_pane_names(&cards),
                ));
            }
        }
        let detail = startup_details(remaining.iter().find_map(|pane| pane.reason.as_ref()));
        format!("{}{detail}", sentences.join(" "))
    }

    /// `result` answers the launcher; `notice` is what this window shows.
    fn report_startup_notice(
        &mut self,
        result: Result<Option<String>, String>,
        notice: TransientNotice,
    ) -> Task<Message> {
        self.startup_gate.retire_inspections();
        self.startup_gate.reported = true;
        self.startup_gate.awaits_loading = false;
        instance::finish_window_restore();
        self.startup_gate.reported_notice = Some(notice.message.clone());
        self.status = Some(if result.is_err() {
            notice.with_key(NoticeKey::StartupRecovery)
        } else {
            notice
        });
        report(result)
    }

    pub(super) fn resolve_startup_recheck(&mut self, job: &str) -> bool {
        if !self
            .startup_gate
            .rechecked_job
            .is_some_and(|id| uuid::Uuid::parse_str(job) == Ok(id))
        {
            return false;
        }
        self.startup_gate.rechecked_job = None;
        self.startup_gate.late_restore = None;
        self.startup_gate.retained = false;
        self.startup_gate.reported_notice = None;
        self.resolve_notice(NoticeKey::StartupRecovery);
        true
    }

    // An earlier failure belongs to the first launch. Check the panes this
    // window holds now and flush the workspace without reenacting startup.
    #[cfg(target_os = "linux")]
    pub(super) fn recheck_startup(&mut self, request: instance::UiUpdateRequest) -> Task<Message> {
        if let Err(reason) = self.current_startup_verdict() {
            request.answer_recheck(Err(&reason));
            return Task::none();
        }
        self.persist();
        let save = self.capture_workspace_save();
        cosmic::task::future(async move {
            let (settings, saved) = flush_workspace(save).await;
            Message::UiUpdateRechecked(request, settings, saved)
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn finish_startup_recheck(
        &mut self,
        request: instance::UiUpdateRequest,
        settings: Result<SettingsSaved, String>,
        saved: Result<(), String>,
    ) {
        self.settle_settings_save(settings);
        let result = saved
            .map_err(bounded_report)
            .and_then(|()| self.current_startup_verdict());
        if result.is_ok()
            && let instance::UiUpdateAction::Recheck(job) = request.action
        {
            self.startup_gate.rechecked_job = Some(job);
            if let Ok(Some(notes)) = &result {
                self.status = Some(self.startup_pane_notice(notes));
            }
        }
        request.answer_recheck(
            result
                .as_ref()
                .map(|notes| notes.as_ref().map(|notes| notes.message.as_str()))
                .map_err(String::as_str),
        );
    }

    #[cfg(target_os = "linux")]
    fn current_startup_verdict(&self) -> Result<Option<PaneNotes>, String> {
        if self.window_exit.update_prepared
            || self.window_exit.exit.is_some()
            || !self.startup_gate.reported
        {
            return Err("the window is still changing its update state".into());
        }
        match self.inspect_startup_panes() {
            Ok(None) => Ok(None),
            Err(StartupReport::PaneNotes(mut notes)) => {
                notes.message = bounded_report(notes.message);
                Ok(Some(notes))
            }
            Err(StartupReport::Incomplete(reason)) => Err(bounded_report(reason)),
            Ok(Some(pending)) => Err(bounded_report(
                self.reconnecting_report(&pending).message().to_owned(),
            )),
        }
    }

    pub(super) fn startup_report_failed(&mut self) {
        self.startup_gate.retire_inspections();
        self.startup_gate.reported = true;
        instance::finish_window_restore();
    }

    pub(super) fn startup_panes_saved(
        &mut self,
        settings: Result<SettingsSaved, String>,
        saved: Result<(), String>,
    ) -> Task<Message> {
        self.startup_gate.saving = false;
        self.settle_settings_save(settings);
        if let Err(error) = saved {
            return self.finish_startup_with_notice(StartupReport::Incomplete(format!(
                "recovery-incomplete: saved panes reconnected, but what was recovered could not be saved: {error}. This window remains available; retry saving before updating again."
            )));
        }
        match self.inspect_startup_panes() {
            Ok(None) => {}
            Ok(Some(_)) => return self.verify_startup_gate(),
            Err(reason) => return self.finish_startup_still_loading(reason),
        }
        self.startup_gate.reported = true;
        instance::finish_window_restore();
        self.allow_empty_channel_sweep();
        // Let offscreen/background terminals continue reconnecting asynchronously
        // after the window emits `ready`.
        Task::batch([report(Ok(None)), self.qualify_startup_terminals()])
    }
}

/// Why a terminal surface does not qualify its saved pane yet.
#[derive(Debug, PartialEq)]
enum Unready {
    /// Attached to the exact terminal on its current connection, under
    /// `attached`, which is not the complete proof the pane's record names.
    Mismatch {
        attached: HostSessionProof,
    },
    Failed(String),
}

/// Whether `surface` is attached to the exact terminal `session` names, on
/// its current connection and under the terminal service that hosts it now:
/// `Ok(false)` while it is still attaching or reconnecting, or why not.
///
/// A detached snapshot is not evidence either way: a hibernated view holds
/// one, and so does a view just woken until its first frame.
fn terminal_surface_ready(
    session: &TerminalSession,
    surface: &TerminalSurface,
) -> Result<bool, Unready> {
    if surface.terminal_id() != session.id {
        return Err(Unready::Failed(
            "The terminal surface no longer matches this saved pane".to_owned(),
        ));
    }
    // The view's own connection reports a refusal if it gives up.
    let Some(attached) = surface.current_attachment().map_err(Unready::Failed)? else {
        return Ok(false);
    };
    if attached.is_complete() && session.continuity.live_proof().as_ref() == Some(&attached) {
        return Ok(true);
    }
    Err(Unready::Mismatch { attached })
}

/// The report for a view this window shows that was never admitted.
fn views_incomplete(hold: &str) -> String {
    format!(
        "recovery-incomplete: this window's projects did not finish loading: {hold}. Nothing was closed or restarted, and this window stays available. The update has not been verified."
    )
}

/// The first reason known, as it ends a report.
fn startup_details(reason: Option<&String>) -> String {
    reason
        .map(|reason| {
            format!(
                "{DETAILS_LABEL}{}.",
                bounded_detail(reason).trim_end_matches('.')
            )
        })
        .unwrap_or_default()
}

fn launcher_budget(count: usize) -> Duration {
    Duration::from_secs(30 + 30 * count as u64).saturating_sub(LAUNCHER_MARGIN)
}

/// What a pane the gate gave up on says in place of "Starting terminal…".
/// Waiting would not settle it, and starting a replacement is not this
/// window's decision, so it says so instead of offering either.
pub(super) fn unavailable_terminal_caption(reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!(
            "This terminal could not reconnect. {}. Nothing was closed or restarted.",
            reason_sentence(reason)
        ),
        None => "This terminal could not reconnect. Nothing was closed or restarted. The notice in this window has the details.".to_owned(),
    }
}

/// What an opened terminal shows while its start is held for the registry.
/// Opening it is all that was needed, so releasing it attaches it here.
pub(super) fn held_terminal_caption(reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!(
            "This terminal reconnects here once your projects have loaded. {}. Nothing was closed or restarted.",
            reason_sentence(reason)
        ),
        None => "This terminal reconnects here once your projects have loaded. Nothing was closed or restarted.".to_owned(),
    }
}

/// What an opened terminal shows once the daemon has kept its original owners:
/// waiting would not bring it back, so it points at the notice's steps.
const RETAINED_TERMINAL_CAPTION: &str = "This terminal cannot reconnect until the background service restarts. Nothing was closed or restarted. The notice in this window has the steps.";

fn reason_sentence(reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    let mut letters = reason.chars();
    letters.next().map_or(String::new(), |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

/// Splits at the first details label outside quoted pane names.
fn split_details(text: &str) -> (&str, Option<&str>) {
    let mut depth = 0usize;
    for (index, ch) in text.char_indices() {
        if depth == 0 && text[index..].starts_with(DETAILS_LABEL) {
            return (&text[..index], Some(&text[index + DETAILS_LABEL.len()..]));
        }
        match ch {
            '\u{201c}' => depth += 1,
            '\u{201d}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    (text, None)
}

/// What a report tells the updater, which this window leaves out of what it
/// shows.
const NOT_VERIFIED: &str = " The update has not been verified.";

/// What this window shows for `reason`. The handshake prefix tells the
/// launcher how to treat the report and means nothing to the person reading;
/// the component's own wording goes beneath the message, as details.
fn incomplete_notice(reason: &str) -> TransientNotice {
    let text = reason
        .strip_prefix(instance::UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
        .unwrap_or(reason);
    let (message, details) = split_details(text);
    let details = details.map(|details| details.trim_end_matches('.'));
    let mut chars = message.chars();
    let notice = TransientNotice::warning(
        Raised::Background,
        chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect::<String>())
            .unwrap_or_default(),
    );
    match details {
        Some(details) => notice.with_details(details.to_owned()),
        None => notice,
    }
}

fn read_startup_state(socket: PathBuf) -> Result<Observation, String> {
    let mut client =
        crate::control::ControlClient::connect(&socket).map_err(|error| error.to_string())?;
    let proof = client.proof().clone();
    let state = client.startup_state().map_err(|error| error.to_string())?;
    Ok(Observation {
        socket,
        proof,
        state,
    })
}

/// Only a confirmed, unresolved restore schedules a follow-up request.
fn inspect_late_restore(restore: LateRestore) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(INSPECT_EVERY).await;
        let socket = restore.socket.clone();
        let outcome = tokio::task::spawn_blocking(move || read_startup_state(socket))
            .await
            .map_err(|error| error.to_string())
            .and_then(|state| state);
        Message::LateStartupStateInspected(Box::new(LateInspection { restore, outcome }))
    })
}

/// The production producer and private fixtures share this exact worker
/// boundary. Eligibility and physical occupancy are retired independently.
fn inspection_task(
    context: InspectionContext,
    inspect: impl FnOnce() -> Result<Observation, String> + Send + 'static,
) -> Task<Message> {
    cosmic::task::future(async move {
        let outcome = tokio::task::spawn_blocking(inspect)
            .await
            .map_err(|error| error.to_string())
            .and_then(|state| state);
        Message::StartupStateInspected(Inspection { context, outcome })
    })
}

/// What the window says when its daemon, on `device` unless it is this
/// computer's, kept its original owners after a failed restore; the daemon's
/// own reason goes beneath it as details. The hold lasts as long as its
/// daemon, which admits fresh work beside it and stops only once no held
/// original owns work, so its steps end there.
fn retained_text(device: Option<&str>) -> String {
    let (update, there, stop) = match device {
        Some(device) => (
            format!("The update of {device}"),
            " there",
            format!("`cagents daemon stop` on {device} and reopen cagents here"),
        ),
        None => (
            "The update".to_owned(),
            "",
            "`cagents daemon stop` and reopen cagents".to_owned(),
        ),
    };
    format!(
        "{update} couldn't reopen some chats and terminals{there}. Any that were still running were left running, and nothing was deleted. You can start new ones meanwhile. To open the earlier ones again, first let those still running finish, or close them. Then run {stop}, which also closes the new ones."
    )
}

/// The device this window shows, unless it is this computer.
fn shown_device() -> Option<&'static str> {
    crate::device::selected().map(|device| device.name.as_str())
}

fn retained_notice(detail: &str) -> TransientNotice {
    TransientNotice::warning(Raised::Background, retained_text(shown_device()))
        .with_details(bounded_detail(detail))
}

/// How the retained report begins, in the words of every build that has
/// written one, in lower case.
const RETAINED_LEADS: [&str; 2] = [
    "the background service could not reconnect saved chats and terminals after the update",
    "the terminal service could not reconnect saved sessions after the update",
];

/// Whether a failed update's message, in lower case, holds a retained report.
pub(super) fn is_retained_report(message: &str) -> bool {
    RETAINED_LEADS.iter().any(|lead| message.contains(lead))
}

/// A failed update's job as someone reads it. The updater that wrote the
/// message is the build updated from, which may list each window's handshake
/// report in turn, so this is decided here rather than where it is written.
pub(super) struct UpdateFailure {
    /// Fits a control's label.
    pub(super) summary: String,
    pub(super) notice: TransientNotice,
    /// Says what this window's own retained report already says.
    #[cfg(test)]
    pub(super) retained: bool,
}

pub(super) fn update_failure(message: &str) -> UpdateFailure {
    let grouped = group_window_reports(message);
    if is_retained_report(&grouped.to_lowercase()) {
        return UpdateFailure {
            summary: "saved chats and terminals could not be fully restored".to_owned(),
            notice: TransientNotice::warning(Raised::Asked, retained_text(None))
                .with_details(grouped),
            #[cfg(test)]
            retained: true,
        };
    }
    let (text, details) = split_details(&grouped);
    let details = details.map(|details| details.trim_end_matches('.'));
    let notice = TransientNotice::error(Raised::Asked, text);
    let notice = match details {
        Some(details) => notice.with_details(details),
        None => notice,
    };
    UpdateFailure {
        summary: text.trim_end_matches('.').to_owned(),
        notice,
        #[cfg(test)]
        retained: false,
    }
}

/// Parses `primary: report; window-2: report` and reads it the way the current
/// updater writes it. Anything else, a report's own semicolons included, is
/// left alone apart from a leading handshake prefix.
fn group_window_reports(message: &str) -> String {
    let is_slot = |slot: &str| {
        slot == "primary"
            || slot
                .strip_prefix("window-")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut reports: Vec<(&str, String)> = Vec::new();
    for piece in message.split("; ") {
        match piece.split_once(": ") {
            Some((slot, report)) if is_slot(slot) => reports.push((slot, report.to_owned())),
            _ => match reports.last_mut() {
                Some((_, report)) => {
                    report.push_str("; ");
                    report.push_str(piece);
                }
                None => {
                    return message
                        .strip_prefix(instance::UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
                        .unwrap_or(message)
                        .to_owned();
                }
            },
        }
    }
    instance::relaunch_failure(reports.len(), &reports)
}

/// The daemon's reason on one line, bounded to fit the launcher's handshake.
fn bounded_detail(detail: &str) -> String {
    let mut detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if detail.len() > MAX_DAEMON_DETAIL_BYTES {
        let end = (0..=MAX_DAEMON_DETAIL_BYTES)
            .rev()
            .find(|&end| detail.is_char_boundary(end))
            .unwrap_or(0);
        detail.truncate(end);
        detail.push('…');
    }
    detail
}

/// The daemon kept its original owners after a failed restore. That does not
/// resolve by waiting, so the launcher learns at once, with the daemon's
/// reason, and the window stays available.
fn retained_reason(detail: &str) -> String {
    let detail = bounded_detail(detail);
    let detail = detail.trim_end_matches('.');
    format!(
        "recovery-incomplete: the background service could not reconnect saved chats and terminals after the update: {detail}. Their original processes were kept and nothing was closed or deleted; this window remains available. The update has not been verified."
    )
}

/// What a settled gate does next.
enum Settled {
    Save,
    Wait,
    Report(String),
}

/// Every pane this window shows reconnected, but the daemon's restore can
/// still keep their original owners; the update is not verified.
fn restoring_reason(awaiting: u64) -> String {
    format!(
        "recovery-incomplete: this window's saved panes reconnected, but the background service was still restoring {} after the update. The window remains available. The update has not been verified.",
        match awaiting {
            1 => "1 saved chat or terminal".to_owned(),
            count => format!("{count} saved chats and terminals"),
        }
    )
}

/// Every pane this window shows reconnected, but the daemon did not confirm
/// for exactly these owners that its restore had finished.
fn unconfirmed_reason() -> String {
    "recovery-incomplete: this window's saved panes reconnected, but the background service did not confirm that it had finished restoring saved chats and terminals. The window remains available. The update has not been verified.".to_owned()
}

/// Where waiting panes are, and how to check on them.
fn they_stay(count: usize) -> &'static str {
    match count {
        1 => "It stays in this window, which remains available; open it to see its status",
        _ => "They stay in this window, which remains available; open them to see their status",
    }
}

fn is_or_are(count: usize) -> &'static str {
    match count {
        1 => "is",
        _ => "are",
    }
}

fn pronoun(count: usize) -> &'static str {
    match count {
        1 => "it",
        _ => "them",
    }
}

fn saved_panes(count: usize) -> String {
    match count {
        1 => "1 saved pane".to_owned(),
        count => format!("{count} saved panes"),
    }
}

/// A pane title on one line, bounded so a notice naming several still fits
/// the launcher's handshake line.
fn pane_title(title: &str) -> String {
    let mut title = title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['\u{201c}', '\u{201d}'], "\"");
    if let Some((end, _)) = title.char_indices().nth(MAX_PANE_TITLE_CHARS) {
        title.truncate(end);
        title.push('\u{2026}');
    }
    title
}

/// The gate's own next check; it is the only poll loop.
fn poll() -> Task<Message> {
    cosmic::task::future(async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        Message::VerifyStartupPanes
    })
}

/// `reason` cut to what the launcher accepts, keeping its recovery prefix: past
/// its limit the launcher treats the window as broken and closes it.
fn bounded_report(mut reason: String) -> String {
    if reason.len() > MAX_REPORT_BYTES {
        let end = (0..=MAX_REPORT_BYTES - '\u{2026}'.len_utf8())
            .rev()
            .find(|&end| reason.is_char_boundary(end))
            .unwrap_or(0);
        reason.truncate(end);
        reason.push('\u{2026}');
    }
    reason
}

fn report(result: Result<Option<String>, String>) -> Task<Message> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || match result {
            Ok(Some(notes)) => instance::report_ui_startup_with_pane_notes(&bounded_report(notes)),
            Ok(None) => instance::report_ui_startup(&Ok(())),
            Err(reason) => instance::report_ui_startup(&Err(bounded_report(reason))),
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
        Message::StartupReported(result)
    })
}

#[cfg(test)]
mod attachment_tests;
#[cfg(test)]
impl Cagents {
    /// Completes the inspection the gate reserved, with the daemon answering
    /// `state` under `proof`.
    pub(in crate::app) fn fixture_answer_startup_under(
        &mut self,
        proof: crate::model::HostSessionProof,
        state: StartupState,
    ) -> Task<Message> {
        let context = self
            .startup_gate
            .inspecting
            .clone()
            .expect("the gate reserved no inspection");
        let socket = self.startup_gate.fixture_endpoint.clone().unwrap();
        self.startup_state_inspected(Inspection {
            context,
            outcome: Ok(Observation {
                socket,
                proof,
                state,
            }),
        })
    }
}

#[cfg(test)]
mod tests;
