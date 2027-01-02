//! Workspace projection scope tracking, pipeline timing diagnostics, deferred
//! save scheduling, replica capture debt, and viewport update helpers.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use cosmic::app::Task;

use crate::model::{CardId, CardKind, Exposure, Residency, TerminalContinuity, TerminalSession};
use crate::workspace::{ViewportUpdate, Workspace};
use crate::workspace_widget::WorkspaceViewportEvent;

use super::routing::{background_poll, repaint_tick, shares_projection};
use super::{Cagents, Message, NoticeSeverity};

/// How much of the workspace projection an update has to rebuild. Busy
/// terminals wake about once per frame each, so a wake that changed nothing a
/// projection reads must not pay for every card's sidebar, chrome and
/// protection bookkeeping.
///
/// Every update projects `Full` unless what handled its message declares
/// less: a handler that knows what it changed returns its projection beside
/// its task, as [`Cagents::update_chat_ui`] and [`Cagents::update_chrome_ui`]
/// do, and `update` projects that instead. A message nothing declares for keeps the
/// full projection, so a new or changed handler is correct before it is
/// fast. Tests check every narrower declaration against the full projection
/// (`projection_oracle`).
/// Which cards' sidebar status changed when [`Projection::SidebarStatus`] is
/// owed. Naming the affected card(s) lets the sidebar refresh only the owning
/// channel and project row when workspace structure is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SidebarStatusScope {
    Card(CardId),
    Cards(Vec<CardId>),
    All,
}

impl SidebarStatusScope {
    pub(super) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::All, _) | (_, Self::All) => Self::All,
            (Self::Card(left), Self::Card(right)) if left == right => Self::Card(left),
            (Self::Card(left), Self::Card(right)) => Self::Cards(vec![left, right]),
            (Self::Cards(mut cards), Self::Card(card))
            | (Self::Card(card), Self::Cards(mut cards)) => {
                if !cards.contains(&card) {
                    cards.push(card);
                }
                Self::Cards(cards)
            }
            (Self::Cards(mut left), Self::Cards(right)) => {
                for card in right {
                    if !left.contains(&card) {
                        left.push(card);
                    }
                }
                Self::Cards(left)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Projection {
    /// Nothing any projection reads changed: grid output, repaint ticks.
    Unchanged,
    /// Only a runtime-reported card title changed. Card chrome and the window
    /// title are the only projections that read it.
    Chrome,
    /// Stable shared presentation, including retained local scope members.
    ScopedChrome(Vec<CardId>),
    /// Only a terminal's transcript probe changed, or its retry time came.
    /// Nothing but the probe stage reads probes, and that stage starts the
    /// probes now due.
    TranscriptProbes,
    /// Only what the Changes and Files panel lists was read again. `view`
    /// draws it, and only the source control stages read it, to start the
    /// reads it now owes.
    SourceControl,
    /// Only a chat's activity, attention, schedule, background work or
    /// decision count changed. Sidebar channel/worktree/chat rows and an
    /// open palette reflect it; worktree protections, ownership, source
    /// control, chrome, inspectors and probes do not.
    SidebarStatus(SidebarStatusScope),
    /// Anything else, including every user action.
    Full,
}

impl Projection {
    /// The variant's name, which the UI thread trace reports.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Unchanged => "Unchanged",
            Self::Chrome => "Chrome",
            Self::ScopedChrome(_) => "ScopedChrome",
            Self::TranscriptProbes => "TranscriptProbes",
            Self::SourceControl => "SourceControl",
            Self::SidebarStatus(_) => "SidebarStatus",
            Self::Full => "Full",
        }
    }

    /// The projection that brings both declarations' changes up to date:
    /// either one when the other changed nothing, one declared twice, and
    /// otherwise the full projection.
    pub(super) fn widen(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unchanged, projection) | (projection, Self::Unchanged) => projection,
            (Self::SidebarStatus(left), Self::SidebarStatus(right)) => {
                Self::SidebarStatus(left.merge(right))
            }
            (projection, other) if projection == other => projection,
            _ => Self::Full,
        }
    }
}

/// What the messages dispatched since the last projection owe it. `update`
/// owes what its own message's handler declares, and each message a handler
/// dispatches within it adds its own, so the update projects once for all
/// of them (`Cagents::dispatch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwedProjection {
    pub(super) projection: Projection,
    /// The full projection is owed only for the camera: panning and
    /// resizing the workspace, which move no label or binding.
    pub(super) camera_only: bool,
    /// A message that moves the focus or the sidebar's rows owes the
    /// sidebar's row selection a reconciliation.
    pub(super) reconcile_row_selection: bool,
    /// The shared workspace model changed, so the replica snapshot is
    /// materialized before chrome reads it.
    pub(super) model_update: bool,
    /// The window's saved view changed. It is captured once the projection
    /// has rebound what the view shows, such as the source-control panel's
    /// worktree and its filter, so the save never holds the binding being
    /// replaced.
    pub(super) save_view: bool,
}

impl OwedProjection {
    /// The full projection, owed for more than the camera.
    pub(super) fn full() -> Self {
        Self {
            projection: Projection::Full,
            camera_only: false,
            reconcile_row_selection: false,
            model_update: false,
            save_view: false,
        }
    }

    /// This projection, then a save of the window's view.
    pub(super) fn saving_view(self) -> Self {
        Self {
            save_view: true,
            ..self
        }
    }

    /// What two dispatched messages owe between them.
    pub(super) fn merge(self, other: Self) -> Self {
        let camera_only = self.owes_only_camera() && other.owes_only_camera();
        let projection = self.projection.widen(other.projection);
        Self {
            camera_only: camera_only && projection == Projection::Full,
            projection,
            reconcile_row_selection: self.reconcile_row_selection || other.reconcile_row_selection,
            model_update: self.model_update || other.model_update,
            save_view: self.save_view || other.save_view,
        }
    }

    /// Whether this owes nothing beyond what moving the camera does.
    pub(super) fn owes_only_camera(&self) -> bool {
        self.projection == Projection::Unchanged || self.camera_only
    }
}

/// The full projection a run of background arrivals shares.
///
/// Opening a window answers every restored conversation and project at about
/// the same time, as reconnecting to the background service does. Projecting
/// the whole workspace after each answer costs the UI thread several
/// milliseconds apiece before the next frame, which can show only the last.
/// So such a message ([`shares_projection`]) leaves its full projection
/// owed here, and [`Message::SharedProjectionDue`], queued behind the arrivals
/// already waiting, runs it once for all of them. Any other message runs it
/// first (`Cagents::admit`), so only arrivals and the frames between them ever
/// see it owed.
#[derive(Debug)]
pub(super) struct SharedProjection {
    enabled: bool,
    owed: Option<OwedProjection>,
}

impl SharedProjection {
    /// Tests drive one message at a time and read what it projected, so only
    /// those about sharing turn it on ([`Self::enable`]). A development
    /// session that checks every projection runs each at once for the same
    /// reason.
    pub(super) fn for_window() -> Self {
        #[cfg(test)]
        let enabled = false;
        #[cfg(all(not(test), feature = "development"))]
        let enabled = !super::projection_oracle::enabled();
        #[cfg(not(any(test, feature = "development")))]
        let enabled = true;
        Self {
            enabled,
            owed: None,
        }
    }

    #[cfg(test)]
    pub(super) fn enable(&mut self) {
        self.enabled = true;
    }

    /// Whether the full projection `message` owes may be shared.
    pub(super) fn shares_after(&self, message: &Message) -> bool {
        self.enabled && shares_projection(message)
    }

    /// Whether an owed projection has to run before `message` is handled.
    pub(super) fn due_before(&self, message: &Message) -> bool {
        self.owed.is_some()
            && !shares_projection(message)
            && !repaint_tick(message)
            && !background_poll(message)
            && !matches!(message, Message::SharedProjectionDue)
    }

    /// Adds to what is owed. The first arrival of a run asks for its
    /// projection.
    pub(super) fn owe(&mut self, owed: OwedProjection) -> Task<Message> {
        match self.owed.take() {
            Some(earlier) => {
                self.owed = Some(earlier.merge(owed));
                Task::none()
            }
            None => {
                self.owed = Some(owed);
                cosmic::task::message(Message::SharedProjectionDue)
            }
        }
    }

    pub(super) fn take(&mut self) -> Option<OwedProjection> {
        self.owed.take()
    }
}

/// Classification of high-frequency conversation-local messages whose
/// `Projection::Unchanged` steady-state updates can skip no-op postlude scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HotChatMessage {
    /// Hidden or metadata-only wakes (`Observed`, `AgentAddresses`,
    /// `HiddenBodyGrew`) that do not touch visible chats, drafts, or labels.
    QuietWake,
    /// `Action::Composer(..)` typing or caret movement in a chat composer.
    Composer,
}

/// What `update` notes before dispatching its message, for the projection
/// and the postlude that follow it.
pub(super) struct UpdateEntry {
    pub(super) channel_cleanup_paused: bool,
    pub(super) notice_control: Option<NoticeSeverity>,
    /// The update's full projection may wait for the run of background
    /// arrivals its message belongs to; see [`SharedProjection`].
    pub(super) shares_projection: bool,
    /// The update's workspace pipeline timing is on, so its chrome
    /// projection times its phases too.
    pub(super) timed: bool,
    pub(super) settled_projection: Task<Message>,
    /// `Some` when the update's message was a hot conversation-local message
    /// that left workspace structure, focus, visibility, notices, accounts,
    /// projects, and pull-request label inputs untouched (`Projection::Unchanged`).
    pub(super) hot_unchanged: Option<HotChatMessage>,
    #[cfg(any(test, feature = "development"))]
    pub(super) oracle_message: Option<Box<str>>,
}

/// What an extracted `update` handler returns; its arm takes it with `handled!`.
pub(super) type Handled = std::ops::ControlFlow<Task<Message>, Task<Message>>;

/// Runtime-reported terminal titles can animate several times a second
/// (spinners, step counters). The durable card follows each one at once, so
/// chrome stays current, but saving it, and publishing it to shared views,
/// waits for this window: a burst of reported titles costs at most one save
/// per window, and the last title is saved within one window of the burst
/// ending. Any earlier save carries the titles with it.
pub(super) const REPORTED_TITLE_SAVE_DELAY: Duration = Duration::from_secs(3);

/// Saving of runtime-reported titles, deferred by [`REPORTED_TITLE_SAVE_DELAY`],
/// and of the browser scroll offsets pages report, which wait the same way.
#[derive(Debug, Default)]
pub(super) struct ReportedTitleSave {
    /// Cards whose reported title changed since the last save that published
    /// titles. Shared views hold those titles back until that save.
    pub(super) cards: HashSet<CardId>,
    /// A browser pane's page was scrolled since the last save.
    pub(super) scroll: bool,
    /// A `ReportedTitleSaveDue` timer is outstanding. Kept apart from
    /// `cards` so a burst interleaved with other saves still arms one timer.
    pub(super) scheduled: bool,
}

/// Inclusive UI-thread wall time for a shared-model notification, including
/// dispatch and projection. This does not measure rendering or presentation.
pub(super) struct WorkspaceUpdateTiming(pub(super) std::time::Instant, pub(super) &'static str);

thread_local! {
    pub(super) static SNAPSHOT_CAPTURE_PARENT: std::cell::Cell<&'static str> =
        const { std::cell::Cell::new("outside_update") };
}

pub(super) struct SnapshotCaptureParent(Option<&'static str>);

impl SnapshotCaptureParent {
    pub(super) fn enter(message: &Message) -> Self {
        if !tracing::enabled!(target: "cagents::workspace_pipeline", tracing::Level::DEBUG) {
            return Self(None);
        }
        let parent = match message {
            Message::WorkspaceModelObserved(_) | Message::WorkspaceModelArrived(_) => "observer",
            Message::ReplicaCaptureDue(_) => "replica_timer",
            _ => "other_update",
        };
        Self(Some(
            SNAPSHOT_CAPTURE_PARENT.with(|active| active.replace(parent)),
        ))
    }
}

impl Drop for SnapshotCaptureParent {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            SNAPSHOT_CAPTURE_PARENT.with(|active| active.set(previous));
        }
    }
}

impl Drop for WorkspaceUpdateTiming {
    fn drop(&mut self) {
        tracing::debug!(
            target: "cagents::workspace_pipeline",
            stage = self.1,
            elapsed_ns = self.0.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            "Applied a shared workspace notification"
        );
    }
}

/// Opt-in phase timing for a selected projection, or for a save and the
/// complete projection it publishes. Disabled tracing does not read the clock
/// or allocate, and phase fields do not replace inclusive time.
pub(super) struct WorkspaceProjectionTiming(Option<std::time::Instant>);

impl WorkspaceProjectionTiming {
    pub(super) fn new(timed: bool) -> Self {
        Self(
            (timed
                && tracing::enabled!(target: "cagents::workspace_pipeline", tracing::Level::DEBUG))
            .then(std::time::Instant::now),
        )
    }

    pub(super) fn mark(&mut self, phase: &'static str) {
        let Some(started) = self.0.as_mut() else {
            return;
        };
        let now = std::time::Instant::now();
        tracing::debug!(
            target: "cagents::workspace_pipeline",
            stage = phase,
            phase_us = now.duration_since(*started).as_micros().min(u64::MAX as u128) as u64,
            "Projected shared presentation phase"
        );
        *started = now;
    }
}

/// The channels holding `card`. An open card's unread update and waiting
/// agent mark every one of their sidebar rows.
pub(super) fn channels_holding(
    channels: &[crate::model::ProjectChannel],
    card: CardId,
) -> impl Iterator<Item = &crate::model::ProjectChannel> {
    channels
        .iter()
        .filter(move |channel| channel.cards.contains(&card))
}

pub(super) fn terminal_completed(session: &TerminalSession) -> bool {
    matches!(
        &session.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: Some(exit),
            ..
        } | TerminalContinuity::Exited { last_exit: exit }
            if exit.code == Some(0) && exit.signal.is_none()
    )
}

/// Whether a terminal's process has ended, cleanly or not.
///
/// An unclean exit is still an end, not a runtime failure: the surface holds
/// the only account of what the process did, and that account is wanted most
/// precisely when the process died badly.
pub(super) fn terminal_ended(session: &TerminalSession) -> bool {
    matches!(
        &session.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: Some(_),
            ..
        } | TerminalContinuity::Exited { .. }
    )
}

pub(super) fn restored_runtime_residency(
    kind: &CardKind,
    _exposure: Exposure,
    durable_residency: &Residency,
) -> Residency {
    match kind {
        CardKind::Terminal(_) => Residency::Hibernated,
        CardKind::Browser(_) => Residency::Hibernated,
        CardKind::Chat(_) => Residency::Hibernated,
        CardKind::Repository(_) | CardKind::PullRequests(_) => durable_residency.clone(),
        // Utility panes hold no process or page, so they are never hibernated.
        CardKind::Settings | CardKind::Accounts | CardKind::Automations | CardKind::Work => {
            Residency::Hot
        }
    }
}

pub(super) fn restored_terminal_residency(
    kind: &CardKind,
    exposure: Exposure,
    durable_residency: &Residency,
) -> Option<Residency> {
    matches!(kind, CardKind::Terminal(_))
        .then(|| restored_runtime_residency(kind, exposure, durable_residency))
}

/// Where a pane is and what its runtime holds, for this window's run only.
///
/// Storage never kept either: a restored card is offscreen and cold until this
/// run's lifecycle says otherwise. Keeping them out of [`crate::model::WorkspaceState`]
/// keeps every scroll, channel switch and hydration from copying and saving
/// the whole workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PanePresence {
    pub(super) exposure: Exposure,
    pub(super) residency: Residency,
}

impl PanePresence {
    pub(super) const ABSENT: Self = Self {
        exposure: Exposure::Offscreen,
        residency: Residency::Cold,
    };
}

impl Default for PanePresence {
    fn default() -> Self {
        Self::ABSENT
    }
}

/// How long a change of where this window is - its focus, channel or
/// worktree - waits to be saved. Navigation comes in bursts: a held key, a
/// pointer moving across one pane after another, a person clicking down the
/// sidebar. Each save projects every shared view and copies the workspace and
/// every chat draft on the UI thread, so a burst is saved once, at its first
/// move plus this delay. Any other save in between carries it along, and
/// nothing outside this window reads it before then. A channel name another
/// window gave, which the shared registry already holds, waits the same way.
pub(super) const NAVIGATION_SAVE_DELAY: Duration = Duration::from_secs(1);

/// What a save writes that a projection reads.
///
/// The navigation it saves was projected when it happened. A save then
/// snapshots the strip into the active channel, which can reorder its panes
/// and drops closed cards from every channel, and prunes pending terminal
/// creations; worktree protections read where editors are
/// (`repository_navigation`). It also writes where the window is
/// (`active_worktree`, `worktree_focus`), its history, drafts and shared-view
/// bookkeeping, none of which a projection reads. When none of these changed,
/// the save leaves nothing to project.
pub(super) struct SavedProjectionInputs {
    channels: Vec<crate::model::ProjectChannel>,
    focused: Option<CardId>,
    pending_terminal_creations: HashSet<CardId>,
    repository_navigation: HashMap<CardId, crate::model::RepositoryNavigation>,
}

impl SavedProjectionInputs {
    pub(super) fn capture(app: &Cagents) -> Self {
        Self {
            channels: app.durable.channels.clone(),
            focused: app.durable.focused,
            pending_terminal_creations: app.durable.pending_terminal_creations.clone(),
            repository_navigation: app.durable.repository_navigation.clone(),
        }
    }

    pub(super) fn unchanged(&self, app: &Cagents) -> bool {
        let durable = &app.durable;
        self.channels == durable.channels
            && self.focused == durable.focused
            && self.pending_terminal_creations == durable.pending_terminal_creations
            && self.repository_navigation == durable.repository_navigation
    }
}

/// What a save deferred by [`NAVIGATION_SAVE_DELAY`] has to do when it falls
/// due. Ordered so that merging two requests keeps the larger one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DeferredSave {
    /// Hand the writer this window's snapshot. The change is to state no
    /// shared view reads, such as a channel's name or where an editor is, so
    /// projecting every view would publish nothing; with a long saved
    /// history, that projection is nearly all of a save's time on the UI
    /// thread.
    Snapshot,
    /// Save as [`Cagents::persist`] does, publishing every view: a change of
    /// channel, worktree or focus can move panes between views.
    Views,
}

#[derive(Default)]
pub(super) struct ReplicaCapture {
    pub(super) pending: Option<ReplicaSnapshotDebt>,
    pub(super) generation: u64,
    pub(super) timer_armed: bool,
    pub(super) rejected: bool,
    #[cfg(test)]
    pub(super) captures: usize,
    #[cfg(test)]
    pub(super) offers: usize,
}

pub(super) struct ReplicaSnapshotDebt {
    pub(super) changes: crate::session::SnapshotChanges,
    pub(super) registry: uuid::Uuid,
    pub(super) workspace: crate::model::WorkspaceId,
    pub(super) writer: crate::session::WriterIdentity,
}

/// What an update changed in the durable workspace beside focus, which decides
/// when [`Cagents::apply_viewport`] hands the workspace to the writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DurableChange {
    /// Nothing: a change of focus alone is saved within
    /// [`NAVIGATION_SAVE_DELAY`].
    None,
    /// The channel or worktree this window shows, or a utility pane shown in
    /// it, saved within [`NAVIGATION_SAVE_DELAY`] like focus.
    Navigation,
    /// Anything else, saved now.
    Content,
}

pub(super) const WORKSPACE_HISTORY_LIMIT: usize = 128;

pub(super) fn update_workspace_viewport(
    workspace: &mut Workspace,
    event: WorkspaceViewportEvent,
) -> (ViewportUpdate, bool) {
    match event {
        WorkspaceViewportEvent::Scrolled(sample) => {
            let width_changed = sample.width != workspace.viewport_width();
            let update = if sample.user_input {
                workspace.native_scroll(sample.offset, sample.width)
            } else {
                workspace.native_layout_scroll(sample.offset, sample.width)
            };
            let synchronize = !sample.user_input
                && (width_changed
                    || (sample.offset - workspace.camera().offset()).abs() > f32::EPSILON);
            (update, synchronize)
        }
        WorkspaceViewportEvent::Resized(width) => (workspace.resize_viewport(width), true),
        // Pointer activation hands the keyboard over itself, through
        // `focus_pane_keyboard_after_entry` and `_after_press`, which leave a
        // control the person chose where it is. The workspace's own request
        // would focus the pane's control regardless.
        // Reading a pane moves nothing; the owner answers it before this.
        WorkspaceViewportEvent::PointerScrolled(_) | WorkspaceViewportEvent::PointerRested(_) => {
            (ViewportUpdate::unchanged(), false)
        }
        WorkspaceViewportEvent::PointerEntered(card) => {
            let update = workspace
                .focus_without_scrolling(card)
                .unwrap_or_else(|_| ViewportUpdate::unchanged());
            workspace.take_widget_focus_request();
            (update, false)
        }
        WorkspaceViewportEvent::PointerFocused { card, .. } => {
            let update = workspace
                .focus_pressed(card)
                .unwrap_or_else(|_| ViewportUpdate::unchanged());
            workspace.take_widget_focus_request();
            (update, true)
        }
        // Reordering also updates the durable order, and following the
        // keyboard reads the pane, so the application owns both.
        WorkspaceViewportEvent::Reordered { .. }
        | WorkspaceViewportEvent::KeyboardStepped { .. } => (ViewportUpdate::unchanged(), false),
        WorkspaceViewportEvent::DragScrolled(offset) => (
            workspace.native_scroll(offset, workspace.viewport_width()),
            true,
        ),
    }
}
