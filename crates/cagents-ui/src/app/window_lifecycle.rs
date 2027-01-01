//! Window exit, dirty-close dialogs, transient notices, and surface visibility for [`Cagents`].

use super::*;
use cosmic::app::Task;
use cosmic::iced::window;

/// Brings `window`, the application's main one, forward without a Wayland
/// activation token.
pub(super) fn raise_window_direct<M: Send + 'static>(window: window::Id) -> Task<M> {
    #[cfg(target_os = "macos")]
    {
        // `winit-appkit`'s `focus_window` is a no-op while the application is
        // hidden (`Cmd+H`). Present through AppKit so unhiding, deminiaturizing,
        // ordering front, and activating all happen together.
        macos_window::present(window)
    }
    #[cfg(not(target_os = "macos"))]
    {
        iced::window::minimize(window, false)
            .chain(iced::window::gain_focus(window))
            .map(cosmic::Action::App)
    }
}

/// Brings `window`, the application's main one, forward.
pub(super) fn raise_window<M: Send + 'static>(
    window: window::Id,
    backend: Option<cosmic::app::cosmic::WindowingSystem>,
    token: Option<String>,
) -> Task<M> {
    if backend == Some(cosmic::app::cosmic::WindowingSystem::Wayland) {
        // Preserve the compositor's token decision on an actual Wayland
        // surface. Compiling Wayland support does not make an X11 window
        // capable of receiving that platform-specific activation command.
        iced::Task::done(cosmic::Action::Cosmic(cosmic::app::Action::Activate(
            token.unwrap_or_default(),
        )))
    } else {
        raise_window_direct(window)
    }
}

/// What the pane strip was asked to do when it refused, for
/// [`Cagents::report_strip_error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StripAttempt {
    /// Adding a new pane.
    Open,
    /// Putting back a pane that was already running, such as an adopted
    /// terminal.
    Restore,
    /// Moving the focus to a pane.
    Focus,
    /// Changing a pane's width.
    Resize,
    /// Taking a pane away.
    Close,
}

impl StripAttempt {
    /// What the person reads when the strip refused this for `pane`, named
    /// as they know it when it can be: what didn't happen, why in their
    /// terms where the refusal says, and the strip's own wording beneath.
    pub(super) fn notice(
        self,
        pane: Option<&str>,
        error: &crate::workspace::WorkspaceError,
    ) -> TransientNotice {
        use crate::workspace::WorkspaceError;
        let verb = match self {
            Self::Open => "open",
            Self::Restore => "show",
            Self::Focus => "move to",
            Self::Resize => "resize",
            Self::Close => "close",
        };
        let pane = pane.unwrap_or(match self {
            Self::Focus => "that pane",
            _ => "the pane",
        });
        // Most refusals are a race the window lost or a broken invariant:
        // only these say something the person can act on or understand.
        let why = match error {
            // A restore has no gesture of the person's to repeat.
            WorkspaceError::CloseAlreadyPending if self == Self::Restore => {
                Some("Another pane is still closing.")
            }
            WorkspaceError::CloseAlreadyPending => {
                Some("Another pane is still closing. Try again shortly.")
            }
            WorkspaceError::CardClosing(_) => Some("It's already closing."),
            WorkspaceError::UnknownCard(_) => Some("It's no longer in this window."),
            WorkspaceError::DuplicateCard(_) => Some("It's already open in this window."),
            _ => None,
        };
        let message = match why {
            Some(why) => format!("Couldn't {verb} {pane}. {why}"),
            None => format!("Couldn't {verb} {pane}."),
        };
        TransientNotice::failure(Raised::asked_if(self != Self::Restore), message, error)
    }
}

/// Update handoff, window-close save, and application exit state for [`Cagents`].
#[derive(Default)]
pub(super) struct ExitState {
    pub(super) update_prepared: bool,
    pub(super) update_flush_pending: bool,
    pub(super) update_generation: u64,
    pub(super) update_committed: bool,
    pub(super) window_close_save: Option<WindowCloseSave>,
    pub(super) window_close_attempt: u64,
    pub(super) verified_exit_snapshot: Option<(u64, Arc<WorkspaceState>)>,
    /// Reopen this window through the launcher once it closes, leaving the
    /// background service and its chats and terminals running.
    pub(super) reopen_on_exit: bool,
    #[cfg(test)]
    pub(super) reopen_dispatched: bool,
    /// Set once the application has committed to exiting. No later close
    /// request may start the exit again.
    pub(super) exit: Option<ApplicationExit>,
    /// Set once all exit steps completed and the final flush grace was scheduled.
    pub(super) exit_finishing: bool,
}

impl ExitState {
    pub(super) fn begin_update_prepare(&mut self) -> u64 {
        self.update_prepared = true;
        self.update_flush_pending = true;
        self.update_committed = false;
        self.update_generation = self.update_generation.wrapping_add(1);
        self.update_generation
    }

    pub(super) fn cancel_update_prepare(&mut self) {
        self.update_prepared = false;
        self.update_flush_pending = false;
        self.update_generation = self.update_generation.wrapping_add(1);
    }

    pub(super) fn begin_update_commit_flush(&mut self) -> Option<u64> {
        if !self.update_prepared || self.update_flush_pending || self.update_committed {
            return None;
        }
        self.update_flush_pending = true;
        Some(self.update_generation)
    }

    pub(super) fn matches_active_update(&self, generation: u64) -> bool {
        generation == self.update_generation && self.update_prepared
    }

    pub(super) fn should_watchdog_update(&self, generation: u64) -> bool {
        self.update_prepared && !self.update_committed && generation == self.update_generation
    }

    pub(super) fn next_window_close_attempt(&mut self) -> u64 {
        self.window_close_attempt = self.window_close_attempt.wrapping_add(1);
        self.window_close_attempt
    }
}

/// Main window size, display scale, tiling/fill state, and macOS traffic-light
/// metrics for [`Cagents`].
pub(super) struct WindowGeometry {
    /// Display (OS/compositor) scale factor, before the user's interface scale
    /// multiplier. Starts at `1.0` until `query_window_scale_factor` or a
    /// native `Rescaled` event reports the window's actual display density.
    pub(super) scale_factor: f32,
    /// Whether the main window's display scale factor has been reported by the
    /// windowing backend. Platforms such as macOS and X11 do not emit
    /// `Rescaled` when a window opens on a HiDPI display, so startup and
    /// initial open query `iced::window::scale_factor` until observed (#7945).
    pub(super) scale_factor_observed: bool,
    /// Starts at an estimate, because the pane density and the strip's viewport
    /// are both derived from it and the surface does not report a width until
    /// it has been mapped. The native Opened and Resized events replace it.
    pub(super) width: f32,
    pub(super) height: f32,
    /// How the main window fills its screen, if it does, so the shell offers
    /// no resize border. Tracked here rather than read from `core`, which only
    /// learns it from Wayland window states. Until the window reports it, what
    /// it was asked to open with.
    pub(super) fill: WindowFill,
    /// What it was asked to open with.
    asked: WindowFill,
    /// Until when what it reports is how it opens, not what the person does.
    pub(super) opening: Option<Instant>,
    /// How it opened without having been asked to, as some compositors have
    /// every window, until it has been neither. Asking for it next time would
    /// be asking for more than it had.
    unasked: WindowFill,
    /// The size the main window reported last, in the system's units:
    /// independent of the interface's scale.
    pub(super) size_there: Option<iced::Size>,
    /// The one of them it had when it last didn't fill its screen.
    free_size: Option<iced::Size>,
    /// The place the main window reported last, in the system's units.
    /// Wayland doesn't say.
    position_there: Option<iced::Point>,
    /// Whether `position_there` was reported while the window filled its
    /// screen, so leaving that state does not mistake the monitor's corner
    /// for the window's own place before the restored move settles.
    position_filled: bool,
    /// Where the main window opens next time, in the system's units. Wayland
    /// doesn't say.
    position: Option<iced::Point>,
    /// Whether `query_window_filled` has answered for the current size.
    fill_answered: bool,
    /// Monotonic counter for `query_window_filled` requests (and resizes), so
    /// an earlier in-flight answer at the same `size_there` cannot overwrite a
    /// newer query's answer.
    pub(super) fill_query_generation: u64,
    /// Whether a Wayland window state has arrived for the main window. Those
    /// events then report maximized and fullscreen, so only a backend without
    /// them, such as X11, needs `query_window_filled` on resizes and state
    /// changes.
    pub(super) state_observed: bool,
    /// Whether the compositor reports the main window's right edge as tiled,
    /// so the shell offers no resize border there.
    pub(super) right_edge_tiled: bool,
    /// Whether the compositor has tiled it along any edge.
    tiled: bool,
    /// Where macOS draws the traffic lights over the window's top-left
    /// corner, in points, once measured. Other systems draw no controls
    /// there.
    pub(super) controls_points: Option<sidebar::WindowControls>,
}

impl Default for WindowGeometry {
    fn default() -> Self {
        Self {
            scale_factor: 1.0,
            scale_factor_observed: false,
            width: 1_600.0,
            height: 900.0,
            fill: WindowFill::default(),
            asked: WindowFill::default(),
            opening: None,
            unasked: WindowFill::default(),
            size_there: None,
            free_size: None,
            position_there: None,
            position_filled: false,
            position: None,
            fill_answered: false,
            fill_query_generation: 0,
            state_observed: false,
            right_edge_tiled: false,
            tiled: false,
            controls_points: None,
        }
    }
}

/// How a window fills its screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowFill {
    pub maximized: bool,
    pub fullscreen: bool,
}

impl WindowFill {
    pub(super) fn any(self) -> bool {
        self.maximized || self.fullscreen
    }
}

/// How long after its first report a window counts as still opening, unless
/// the person maximizes it from its own header first.
const OPENS_WITHIN: Duration = Duration::from_secs(1);

/// How long a window stays where it is before it counts as moved there: each
/// message redraws the window, and a drag moves it with every frame.
const MOVE_SETTLES: Duration = Duration::from_millis(80);

/// Where a window comes to rest.
struct WindowMoves(window::Id);

impl iced::advanced::subscription::Recipe for WindowMoves {
    type Output = Message;

    fn hash(&self, state: &mut iced::advanced::subscription::Hasher) {
        use std::hash::Hash;

        std::any::TypeId::of::<Self>().hash(state);
        self.0.hash(state);
    }

    fn stream(
        self: Box<Self>,
        input: iced::advanced::subscription::EventStream,
    ) -> iced::futures::stream::BoxStream<'static, Self::Output> {
        use iced::advanced::subscription::Event;
        use iced::futures::{StreamExt, future::ready};

        let main = self.0;
        let moves = input.filter_map(move |event| {
            ready(match event {
                Event::Interaction {
                    window,
                    event: iced::Event::Window(window::Event::Moved(position)),
                    ..
                } if window == main => Some(position),
                _ => None,
            })
        });
        settled(moves)
            .map(move |position| Message::WindowMoved {
                window: main,
                position,
            })
            .boxed()
    }
}

/// The last of each run of `moves`.
fn settled<T>(
    moves: impl iced::futures::Stream<Item = T> + Unpin,
) -> impl iced::futures::Stream<Item = T> {
    use iced::futures::StreamExt;

    iced::futures::stream::unfold(moves, |mut moves| async move {
        let mut last = moves.next().await?;
        while let Ok(Some(next)) = tokio::time::timeout(MOVE_SETTLES, moves.next()).await {
            last = next;
        }
        Some((last, moves))
    })
}

impl WindowGeometry {
    /// The window as it opens with `frame`.
    pub(super) fn opening(frame: WindowFrame) -> Self {
        let asked = WindowFill {
            maximized: frame.maximized,
            fullscreen: frame.fullscreen,
        };
        let estimate = Self::default();
        let free_size = frame.size();
        Self {
            width: free_size.map_or(estimate.width, |size| size.width),
            height: free_size.map_or(estimate.height, |size| size.height),
            fill: asked,
            asked,
            free_size,
            position: frame.position(),
            ..estimate
        }
    }

    /// The person fills the screen with it themselves: whatever it reports
    /// from now on isn't how it opened.
    pub(super) fn filled_by_hand(&mut self) {
        self.opening = Some(Instant::now());
        self.unasked = WindowFill::default();
    }

    /// What the window is to open with next time.
    pub(super) fn frame(&self) -> WindowFrame {
        // AppKit's zoom is only a size and a place, which are kept as such,
        // and a window goes full screen there once it is shown, not before.
        let fill = if cfg!(target_os = "macos") {
            WindowFill::default()
        } else {
            self.fill
        };
        WindowFrame {
            width: self.free_size.map(|size| size.width),
            height: self.free_size.map(|size| size.height),
            maximized: fill.maximized && !self.unasked.maximized,
            fullscreen: fill.fullscreen && !self.unasked.fullscreen,
            x: self.position.map(|position| position.x),
            y: self.position.map(|position| position.y),
        }
    }

    /// The window as it is now, for the process that takes its place.
    pub(super) fn now(&self, focused: bool) -> WindowNow {
        // Until it reports, it is only known what it was asked to open with.
        let fill = self.opening.map(|_| self.fill).unwrap_or_default();
        WindowNow {
            width: self.size_there.map(|size| size.width),
            height: self.size_there.map(|size| size.height),
            maximized: fill.maximized,
            fullscreen: fill.fullscreen,
            tiled: self.tiled,
            focused,
        }
    }

    pub(super) fn size(&self) -> iced::Size {
        iced::Size::new(self.width, self.height)
    }

    pub(super) fn observe_scale_factor(&mut self, scale_factor: f32) -> bool {
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return false;
        }
        self.scale_factor = scale_factor;
        self.scale_factor_observed = true;
        true
    }

    /// A Wayland window state, which arrives before the size that goes with it.
    pub(super) fn observe_edge_state(
        &mut self,
        fill: WindowFill,
        tiled: bool,
        right_edge_tiled: bool,
    ) {
        self.state_observed = true;
        self.tiled = tiled;
        self.observe_fill(fill);
        self.right_edge_tiled = right_edge_tiled;
    }

    /// Advances and returns the generation for the next `query_window_filled`
    /// request, invalidating any earlier in-flight query.
    pub(super) fn next_fill_query_generation(&mut self) -> u64 {
        self.fill_query_generation = self.fill_query_generation.wrapping_add(1);
        self.fill_query_generation
    }

    /// The backend's answer to `query_window_filled`, asked while the window
    /// had the size `asked_at` at `generation`. One that a later size, a newer
    /// query, or a Wayland state has overtaken says nothing any more.
    pub(super) fn observe_queried_fill(
        &mut self,
        fill: WindowFill,
        asked_at: Option<iced::Size>,
        generation: u64,
    ) {
        if self.state_observed
            || self.size_there != asked_at
            || generation != self.fill_query_generation
        {
            return;
        }
        self.fill_answered = true;
        self.observe_fill(fill);
        self.keep_free_size();
    }

    fn observe_fill(&mut self, fill: WindowFill) {
        let now = Instant::now();
        if now < *self.opening.get_or_insert(now + OPENS_WITHIN) {
            self.unasked = WindowFill {
                maximized: fill.maximized && !self.asked.maximized,
                fullscreen: fill.fullscreen && !self.asked.fullscreen,
            };
        } else if !fill.any() {
            self.unasked = WindowFill::default();
        }
        self.fill = fill;
    }

    /// Whether its size and place are its screen's rather than its own.
    fn is_filled(&self) -> bool {
        if cfg!(target_os = "macos") {
            self.fill.fullscreen
        } else {
            self.fill.any() || self.tiled
        }
    }

    fn keep_free_size(&mut self) {
        self.keep_free_size_with(cfg!(target_os = "macos"));
    }

    fn keep_free_size_with(&mut self, keep_position_while_filled: bool) {
        if !self.is_filled() {
            if let Some(size) = self.size_there {
                self.free_size = Some(size);
            }
            if !self.position_filled
                && let Some(position) = self.position_there
            {
                self.position = Some(position);
            }
        } else if let Some(position) = self.position_there {
            self.position_filled = true;
            // On macOS, native full screen places the window at (0, 0) behind
            // the menu bar. Saving that origin would reopen the next normal
            // window under the menu bar instead of its pre-fullscreen spot (or
            // AppKit's default placement).
            if !keep_position_while_filled
                && let Some(size) = self.size_there
                && self
                    .position
                    .is_none_or(|saved| !iced::Rectangle::new(position, size).contains(saved))
            {
                self.position = Some(position);
            }
        }
    }

    pub(super) fn observe_position(&mut self, position: iced::Point, ui_scale: f32) {
        let position = iced::Point::new(
            (position.x * ui_scale).round(),
            (position.y * ui_scale).round(),
        );
        if !position.x.is_finite() || !position.y.is_finite() {
            return;
        }
        self.position_there = Some(position);
        self.position_filled = false;
        if self.state_observed || self.fill_answered {
            self.keep_free_size();
        }
    }

    pub(super) fn observe_resize(&mut self, size: iced::Size, ui_scale: f32) {
        let known = |length: f32| length.is_finite() && length > 0.0;
        if known(size.height) {
            self.height = size.height;
        }
        if known(size.width) {
            self.width = size.width;
        }
        if known(size.width) && known(size.height) {
            // The interface's scale leaves fractions of what was a whole size.
            self.size_there = Some(iced::Size::new(
                (size.width * ui_scale).round(),
                (size.height * ui_scale).round(),
            ));
        }
        if self.state_observed {
            self.keep_free_size();
        } else {
            self.fill_answered = false;
            self.fill_query_generation = self.fill_query_generation.wrapping_add(1);
        }
    }

    pub(super) fn apply_ui_scale_change(&mut self, previous_scale: f32, new_scale: f32) {
        let ratio = previous_scale / new_scale;
        self.width *= ratio;
        self.height *= ratio;
    }

    pub(super) fn edge_inset(&self, ui_scale: f32) -> f32 {
        if cfg!(target_os = "macos") || self.fill.any() || self.right_edge_tiled {
            0.0
        } else {
            design::WINDOW_RESIZE_BORDER / ui_scale
        }
    }

    pub(super) fn window_controls(&self, ui_scale: f32) -> Option<sidebar::WindowControls> {
        self.controls_points
            .map(|controls| sidebar::WindowControls {
                width: controls.width / ui_scale,
                height: controls.height / ui_scale,
                ..controls
            })
    }
}

impl Cagents {
    /// Where the main window comes to rest, where the system says: a Wayland
    /// compositor doesn't.
    pub(super) fn window_moves_subscription(&self) -> iced::Subscription<Message> {
        match self.core.main_window_id() {
            Some(main) if !self.window_geometry.state_observed => {
                iced::advanced::subscription::from_recipe(WindowMoves(main))
            }
            _ => iced::Subscription::none(),
        }
    }

    /// How a notice names a pane: quoted, by the title its tab shows, so a
    /// terminal reads as its numbered tab rather than a name several tabs
    /// share. The notice log is shared by every pane, so "this conversation"
    /// would not say which.
    pub(super) fn notice_pane_name(&self, card: CardId) -> Option<String> {
        self.card_state(card)
            .map(|state| self.repository_chrome(state))
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .map(|name| format!("“{name}”"))
    }

    /// Sentence-start subject naming `card`, or `"This pane"` when unnamed.
    pub(super) fn notice_pane_subject(&self, card: CardId) -> String {
        self.notice_pane_name(card)
            .unwrap_or_else(|| "This pane".to_owned())
    }

    fn close_kept_condition_holds(&self, card: CardId, condition: CloseKeptCondition) -> bool {
        match condition {
            CloseKeptCondition::Transferring => self.pane_transfer_pending(card),
            CloseKeptCondition::TerminalStarting => self.pending_terminal_spawn(card),
            CloseKeptCondition::ReviewCheckout => self.has_review_checkout_blocker(card),
            CloseKeptCondition::ViewsConnecting => {
                self.shared_views_unanswered() || self.shared_views.held_ended.contains(&card)
            }
            CloseKeptCondition::UpdatePrepared => self.window_exit.update_prepared,
        }
    }

    /// Withdraws a [`NoticeKey::CloseKept`] notice on `card` if it was raised
    /// for `condition`, leaving unrelated close refusals intact.
    pub(super) fn resolve_close_kept_if(&mut self, card: CardId, condition: CloseKeptCondition) {
        if self.status.as_ref().is_some_and(|notice| {
            notice.key == Some(NoticeKey::CloseKept(card))
                && notice.close_kept_while == Some(condition)
        }) {
            self.status = None;
        }
        self.notices.resolve_close_kept_if(card, condition);
    }

    pub(super) fn refuse_shared_operation(&mut self, operation: uuid::Uuid) {
        if let Some(card) = self.shared_views.refused(operation)
            && !self.pane_transfer_pending(card)
        {
            self.resolve_close_kept_if(card, CloseKeptCondition::Transferring);
        }
    }

    /// Withdraws what was said about reading or following a project once it
    /// is read or followed again, or is open no more.
    fn resolve_recovered_projects(&mut self) {
        let recovered = self
            .notices
            .entries
            .iter()
            .filter_map(|entry| {
                let key = entry.notice.key.as_ref()?;
                let stands = match key {
                    NoticeKey::GitWatch(project) => self.refresh_ui.git.follow_fails(*project),
                    NoticeKey::GitStatus(project) => self.refresh_ui.git.read_fails(*project),
                    NoticeKey::ProjectLost(project) => self
                        .sidebar_model
                        .project(*project)
                        .is_some_and(|row| row.unreachable.is_some()),
                    _ => return None,
                };
                (!stands).then(|| key.clone())
            })
            .collect::<Vec<_>>();
        for key in recovered {
            self.notices.resolve(key);
        }
    }

    /// Withdraws reports about cards that are gone. A card leaves by many
    /// paths - a close, a deleted worktree or channel, a sign-in's terminal
    /// retiring, another client removing a shared pane - so this holds for
    /// all of them in one place, after every update, rather than in each.
    /// Likewise a card that could not be restored at startup may still open
    /// here, from a shared view that holds it, and its report goes then.
    pub(super) fn resolve_card_notices(&mut self) {
        self.prune_terminal_save_notices();
        self.resolve_worktree_close_notices();
        self.resolve_waits();
        self.resolve_recovered_projects();
        if !self.slots_full() {
            self.notices.resolve(NoticeKey::SlotLimit);
        }
        let closed = self
            .notices
            .entries
            .iter()
            .filter_map(|entry| match entry.notice.key.as_ref() {
                Some(
                    key @ (NoticeKey::ChatAttach(card)
                    | NoticeKey::ChatReturn(card)
                    | NoticeKey::ChatClose(card)
                    | NoticeKey::CloseKept(card)
                    | NoticeKey::Terminal(card, _)
                    | NoticeKey::PaneFailure(card)
                    | NoticeKey::PaneUnload(card)
                    | NoticeKey::TerminalStart(card)
                    | NoticeKey::TerminalSave(card, _)),
                ) if self
                    .card_state(*card)
                    .is_none_or(|state| !state.existence.is_open()) =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for key in closed {
            self.notices.resolve(key);
        }
        if !self.settings_persistence.refused_terminal_themes.is_empty() {
            let cards = &self.durable.cards;
            self.settings_persistence
                .refused_terminal_themes
                .retain(|card| {
                    cards.iter().any(|state| {
                        state.id == *card
                            && state.existence.is_open()
                            && matches!(state.kind, CardKind::Terminal(_))
                    })
                });
            if self.settings_persistence.refused_terminal_themes.is_empty() {
                self.resolve_notice(NoticeKey::TerminalThemes);
            }
        }
        let restored = self
            .notices
            .entries
            .iter()
            .filter_map(|entry| match entry.notice.key.as_ref() {
                Some(key @ NoticeKey::CardRestore(card))
                    if self
                        .card_state(*card)
                        .is_some_and(|state| state.existence.is_open()) =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for key in restored {
            self.notices.resolve(key);
        }
        let settled_close_kept = self
            .notices
            .entries
            .iter()
            .filter_map(
                |entry| match (entry.notice.key.as_ref(), entry.notice.close_kept_while) {
                    (Some(NoticeKey::CloseKept(card)), Some(condition))
                        if !self.close_kept_condition_holds(*card, condition) =>
                    {
                        Some((*card, condition))
                    }
                    _ => None,
                },
            )
            .collect::<Vec<_>>();
        for (card, condition) in settled_close_kept {
            self.resolve_close_kept_if(card, condition);
        }
        if let Some((card, condition)) = self.status.as_ref().and_then(|notice| {
            match (notice.key.as_ref(), notice.close_kept_while) {
                (Some(NoticeKey::CloseKept(card)), Some(condition))
                    if !self.close_kept_condition_holds(*card, condition) =>
                {
                    Some((*card, condition))
                }
                _ => None,
            }
        }) {
            self.resolve_close_kept_if(card, condition);
        }
    }

    fn wait_holds(&self, wait: &Wait) -> bool {
        match wait {
            Wait::Save(card) => self.cards.get(card).is_some_and(|runtime| {
                runtime.is_saving()
                    || matches!(runtime, CardRuntime::Repository(runtime) if runtime.refactor_running())
            }),
            Wait::Line(card) => matches!(
                self.cards.get(card),
                Some(CardRuntime::Repository(runtime)) if runtime.jump_waits()
            ),
            Wait::TerminalStart(card) => self.pending_terminal_spawn(*card),
            Wait::PaneChange(card) => self.pane_move_lifecycle_pending(*card),
            Wait::ProjectOpening(repository) => self.project_ui.is_reopening(repository),
            Wait::ProjectClosing(repository) => self.project_ui.is_closing(repository),
            Wait::DeviceOperation => self.device_operation_pending(),
            Wait::Resume => self.resume_ui.loading,
            Wait::FileChange => self.operation_recovery_pending(),
        }
    }

    /// Says that something asked for has to wait for `wait`, until that is
    /// over. One that is over already leaves the notice as any other.
    pub(super) fn report_wait(&mut self, wait: Wait, notice: TransientNotice) {
        self.status = Some(if self.wait_holds(&wait) {
            notice.with_key(NoticeKey::Wait(wait))
        } else {
            notice
        });
    }

    /// Withdraws refusals whose wait is over, after every update: each wait
    /// ends in several places, and a failure ends it as well as a success.
    fn resolve_waits(&mut self) {
        let over = self
            .notices
            .entries
            .iter()
            .map(|entry| &entry.notice)
            .chain(&self.status)
            .filter_map(|notice| match &notice.key {
                Some(NoticeKey::Wait(wait)) if !self.wait_holds(wait) => Some(wait.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        for wait in over {
            self.resolve_notice(NoticeKey::Wait(wait));
        }
        // Said in a dialog as well, where it stays when the notice is closed.
        if !self.wait_holds(&Wait::DeviceOperation) {
            self.device_ui.withdraw_wait();
        }
        if !self.wait_holds(&Wait::Resume) {
            self.resume_ui.withdraw_wait();
        }
    }

    /// Whether `key` has a report standing, including one raised earlier in
    /// this same update that the log has not drained yet.
    pub(super) fn notice_stands(&self, key: NoticeKey) -> bool {
        self.status
            .as_ref()
            .is_some_and(|notice| notice.key.as_ref() == Some(&key))
            || self.notices.has(key)
    }

    /// Withdraws whatever `key` reported, because its condition no longer
    /// holds, including a report raised earlier in this same update that the
    /// log has not drained yet.
    pub(super) fn resolve_notice(&mut self, key: NoticeKey) {
        if key == NoticeKey::TerminalThemes {
            self.settings_persistence.refused_terminal_themes.clear();
        }
        if self
            .status
            .as_ref()
            .is_some_and(|notice| notice.key.as_ref() == Some(&key))
        {
            self.status = None;
        }
        self.notices.resolve(key);
    }

    /// Records that `card` no longer needs a terminal theme re-applied,
    /// withdrawing the shared [`NoticeKey::TerminalThemes`] summary once
    /// every refusing terminal has started, reconnected, or closed.
    pub(super) fn clear_refused_terminal_theme(&mut self, card: CardId) {
        if self
            .settings_persistence
            .refused_terminal_themes
            .remove(&card)
            && self.settings_persistence.refused_terminal_themes.is_empty()
        {
            self.resolve_notice(NoticeKey::TerminalThemes);
        }
    }

    /// Withdraws what `card`'s terminal last reported, and why it last didn't
    /// start, once it has started or reconnected: neither holds any more.
    pub(super) fn resolve_terminal_notices(&mut self, card: CardId) {
        self.resolve_notice(NoticeKey::TerminalStart(card));
        self.resolve_close_kept_if(card, CloseKeptCondition::TerminalStarting);
        for topic in TerminalTopic::RECOVERABLE {
            self.resolve_notice(NoticeKey::Terminal(card, topic));
        }
        self.clear_refused_terminal_theme(card);
    }

    pub(super) fn set_workspace_surfaces_visible(&mut self, workspace_visible: bool) {
        self.apply_workspace_surface_visibility(workspace_visible);
        self.trim_warm_chats();
    }

    /// [`Self::set_workspace_surfaces_visible`] without applying the warm
    /// chat budget, for a caller that shows the next panes before the budget
    /// is applied: hiding everything first must not cool the chats about to
    /// be shown again.
    pub(super) fn apply_workspace_surface_visibility(&mut self, workspace_visible: bool) {
        let visible_cards = self
            .presence
            .iter()
            .filter(|(_, presence)| presence.exposure == Exposure::Visible)
            .map(|(id, _)| *id)
            .filter(|id| {
                self.card_state(*id)
                    .is_some_and(|card| card.existence.is_open())
            })
            .collect::<HashSet<_>>();
        let page_boxes = if workspace_visible {
            self.page_boxes_on_screen()
        } else {
            Vec::new()
        };
        let mut failures = Vec::new();
        for (id, runtime) in &mut self.cards {
            let visible = (workspace_visible && visible_cards.contains(id))
                || self.quick_chat.shown_card() == Some(*id)
                || page_boxes.contains(id);
            if let Err(error) = runtime.set_visible(visible) {
                failures.push((*id, visible, error));
            }
        }
        self.report_surface_visibility(failures);
    }

    /// Reports the panes one visibility pass could not reach, each as
    /// `(card, whether it was being shown, why)`. Visibility is reapplied on
    /// every pass, so a pass that reaches every pane is what resolves an
    /// earlier failure.
    pub(super) fn report_surface_visibility(&mut self, mut failures: Vec<(CardId, bool, String)>) {
        if failures.is_empty() {
            self.resolve_notice(NoticeKey::SurfaceVisibility);
            return;
        }
        // A pane left showing stale content is the failure the reader can
        // see, so it is the one reported when both kinds happen together.
        let showing = failures.iter().any(|(_, visible, _)| *visible);
        failures.retain(|(_, visible, _)| *visible == showing);
        // Named in saved card order, so which pane a notice leads with does
        // not depend on how a hash map iterates; panes no longer saved come
        // last, and ids break the tie.
        failures.sort_by_cached_key(|(id, _, _)| (self.card_index(*id).unwrap_or(usize::MAX), *id));
        let others = failures.len() - 1;
        let (card, _, error) = failures.swap_remove(0);
        let pane = self.notice_pane_name(card);
        let subject = match (pane, others) {
            (Some(pane), 0) => pane,
            (None, 0) => "A pane".to_owned(),
            (Some(pane), 1) => format!("{pane} and 1 other pane"),
            (Some(pane), others) => format!("{pane} and {others} other panes"),
            (None, others) => format!("{} panes", others + 1),
        };
        let message = match (showing, others) {
            (true, 0) => format!("{subject} may not show its latest content."),
            (true, _) => format!("{subject} may not show their latest content."),
            (false, _) => format!("{subject} may keep updating while hidden."),
        };
        self.status = Some(
            TransientNotice::warning(Raised::Background, message)
                .with_details(error)
                .with_key(NoticeKey::SurfaceVisibility),
        );
    }

    /// The focused pane when it shows a file's text Find can search, its
    /// buffer, a document's rendered preview or a comparison, a pull
    /// request's included: the only context in which the search chord means
    /// "find in this file" rather than "find a project".
    pub(super) fn focused_findable_repository_card(&self) -> Option<CardId> {
        let card = self.workspace.focused()?;
        let file = self.file_on_screen(card)?;
        (file.find_available() || file.find_is_shown()).then_some(card)
    }

    /// The file `card` shows, if it isn't a pull request's description or
    /// list.
    fn file_on_screen(&self, card: CardId) -> Option<&RepositoryRuntime> {
        match self.cards.get(&card)? {
            CardRuntime::Repository(runtime) => Some(runtime),
            CardRuntime::PullRequests(pane) => {
                pane.review.selected().is_some().then_some(&pane.runtime)
            }
            _ => None,
        }
    }

    /// The focused card when its find bar is open, so Escape can close the bar
    /// before it reaches anything behind it.
    pub(super) fn focused_repository_card_with_find(&self) -> Option<CardId> {
        let card = self.workspace.focused()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        self.file_on_screen(card)?.find_is_shown().then_some(card)
    }

    pub(super) fn projects_sidebar_mode(&self) -> SidebarMode {
        if self.chrome_ui.projects_collapsed {
            SidebarMode::Compact
        } else {
            SidebarMode::Expanded
        }
    }

    /// Whether `message` is the open chrome popup's own, such as an
    /// account popover's switch of account or its Refresh, rather than one
    /// aimed past it.
    pub(super) fn chrome_popup_answers(&self, message: &Message) -> bool {
        match message {
            Message::ChromeUi(_) => true,
            Message::AccountUi(action) => action.sent_by_popover() && self.accounts_popup_is_open(),
            Message::ReopenWindow => self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices),
            _ => false,
        }
    }

    /// Whether something over the workspace, the message box included, has
    /// its input.
    pub(super) fn workspace_inputs_blocked(&self) -> bool {
        self.quick_chat.is_shown() || self.inputs_blocked_over_quick_chat()
    }

    /// Whether something drawn over the message box, or in its place, has
    /// the window's input.
    pub(super) fn inputs_blocked_over_quick_chat(&self) -> bool {
        self.modal_is_open() || self.chrome_ui.is_open() || self.palette.is_open()
    }

    pub(super) fn workspace_write_hold_reason(&self) -> Option<&'static str> {
        self.shared_views
            .reopening
            .as_ref()
            .map(|_| chat_ui::WAITING_FOR_WORKSPACE)
    }

    pub(super) fn workspace_write_held(&self) -> bool {
        self.workspace_write_hold_reason().is_some()
    }

    pub(super) fn refuse_workspace_write(&mut self) -> bool {
        let Some(reason) = self.workspace_write_hold_reason() else {
            return false;
        };
        self.status = Some(TransientNotice::warning(Raised::Asked, reason));
        true
    }

    pub(super) fn pane_layout_write_held(&self, card: CardId) -> bool {
        self.workspace_write_held()
            && self
                .card_state(card)
                .is_some_and(|state| !state.kind.is_utility())
            && (self.pane_is_shared(card) || self.durable.active_channel.is_some())
    }

    pub(super) fn refuse_held_pane_layout(&mut self, card: CardId) -> bool {
        self.pane_layout_write_held(card) && self.refuse_workspace_write()
    }

    /// Gives every shown pane the same width, as many side by side as fit
    /// readably, up to the person's panes side by side, keeping the focused
    /// pane in view. Refused,
    /// changing nothing, while a pane it would resize cannot save its layout.
    pub(super) fn fit_panes(&mut self) -> Task<Message> {
        if let Some((resized, ..)) = self.workspace_resize.take() {
            let _ = self.workspace.finish_card_resize(resized);
        }
        // The workspace's slots share the window by their own widths.
        if self.slots_shown() {
            self.slots_ui.slots.clear_widths();
            let Some(update) = self.workspace.fit_panes(self.panes_side_by_side()) else {
                return Task::none();
            };
            let update = self.apply_viewport(update, true, DurableChange::None);
            return Task::batch([update, self.save_window_view_soon()]);
        }
        let Some(width) = self.workspace.fitted_width(self.panes_side_by_side()) else {
            return Task::none();
        };
        let CardWidth::Fraction(fraction) = width else {
            return Task::none();
        };
        let resized = self
            .workspace
            .shown()
            .filter(|card| {
                self.workspace
                    .card(*card)
                    .is_some_and(|pane| pane.width != width)
            })
            .collect::<Vec<_>>();
        if resized
            .iter()
            .any(|card| self.pane_layout_write_held(*card))
        {
            self.refuse_workspace_write();
            return Task::none();
        }
        let Some(update) = self.workspace.fit_panes(self.panes_side_by_side()) else {
            return Task::none();
        };
        for card in &resized {
            if let Some(state) = self.card_state_mut(*card) {
                state.width_fraction = fraction;
            }
        }
        let durable = if resized.is_empty() {
            DurableChange::None
        } else {
            DurableChange::Content
        };
        self.apply_viewport(update, true, durable)
    }

    pub(super) fn resume_workspace_pane_layouts(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        let mut changed = false;
        for (card, (registry, kind, width)) in std::mem::take(&mut self.held_workspace_resizes) {
            if registry != self.workspace_model.identity {
                continue;
            }
            let Some(state) = self
                .card_state_mut(card)
                .filter(|state| state.existence.is_open() && state.kind == kind)
            else {
                continue;
            };
            state.width_fraction = width;
            changed = true;
            if let Ok(update) = self
                .workspace
                .set_card_width(card, CardWidth::Fraction(width))
            {
                tasks.push(self.apply_viewport(update, true, DurableChange::None));
            }
        }
        if changed {
            self.persist();
        }
        Task::batch(tasks)
    }

    /// Chrome popups close when the form returns; these layers keep their
    /// place above it instead.
    pub(super) fn pull_request_restore_covered(&self) -> bool {
        self.modal_is_open() || self.palette.is_open()
    }

    /// Whether what the window draws covers pane `card`'s content: an
    /// inspector over the pane, or a dialog, the workspace switcher, the
    /// palette, a rename or a chrome popup drawn in the window rather than
    /// as a surface above it, or an inspector's menu, which reaches past its
    /// own pane.
    /// A browser page's native surface would draw over any of them, so it
    /// is hidden while one is open.
    #[cfg(target_os = "linux")]
    pub(super) fn pane_page_covered(&self, card: CardId) -> bool {
        let popup_in_window = self.chrome_ui.open_popup().is_some() && !chrome_popup::surfaces();
        let overlay_in_window = (self.palette.is_open() || self.chrome_ui.is_renaming())
            && !self.window_overlay_is_surface();
        let modal_in_window = self.window_layer_open()
            && (!self.modal_is_surface() || self.switcher_awaits_surface());
        modal_in_window
            || overlay_in_window
            || popup_in_window
            || self.quick_chat.is_shown()
            || self.pane_inspectors.menu().is_some()
            || self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay)
    }

    /// A pane's overlay takes input from its covered content, while the other
    /// panes and the inspector's own controls remain usable.
    pub(super) fn pane_content_inputs_blocked(&self, card: CardId) -> bool {
        if self.quick_chat.shown_card() == Some(card) {
            return self.inputs_blocked_over_quick_chat();
        }
        // A page's box is part of its pane.
        let card = self.hosting_pane(card);
        self.workspace_inputs_blocked()
            || self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay)
    }

    pub(super) fn handle_context_inspector_action(
        &mut self,
        action: InspectorAction,
    ) -> Task<Message> {
        match action {
            InspectorAction::Resize { card, width } => {
                self.resize_pane_inspector(card, width);
                Task::none()
            }
            InspectorAction::SetOpen { card, open: false } => self.close_pane_inspector(card),
            InspectorAction::SetOpen { card, open: true } => {
                self.set_pane_inspector_open(card, true)
            }
            InspectorAction::ResizeFinished => {
                self.pane_inspectors.finish_drag();
                // Settings, if open, steps from the dragged width.
                self.settings_ui.draft.set(
                    SettingsField::InspectorWidth,
                    self.settings.inspector_width.to_string(),
                );
                self.save_settings_task(false)
            }
            InspectorAction::CopyLspDiagnostic(diagnostic) => {
                chat_ui::copy_saying(diagnostic.copy_text(), "Copied diagnostic")
            }
            action @ (InspectorAction::RestartLanguageServer(_)
            | InspectorAction::ToggleLanguageServerDetails(_)
            | InspectorAction::DismissLspResults(_)
            | InspectorAction::JumpToLspDiagnostic { .. }
            | InspectorAction::JumpToLspLocation { .. }) => self.update_lsp(action),
        }
    }

    pub(super) fn focused_repository_is_saving(&self) -> bool {
        focused_save_in_flight(self.workspace.focused(), |card| {
            self.cards.get(&card).is_some_and(CardRuntime::is_saving)
        })
    }

    /// Whether the focused pane is writing the files of a rename or a fix.
    pub(super) fn focused_repository_writes_files(&self) -> bool {
        self.workspace.focused().is_some_and(|card| {
            matches!(self.cards.get(&card),
                Some(CardRuntime::Repository(runtime)) if runtime.refactor_running())
        })
    }

    /// Says that a command was turned away because the focused file is being
    /// written, which takes long enough to notice only on a slow disk, or
    /// where a rename or a fix changes many files.
    pub(super) fn report_command_awaits_save(&mut self) {
        let Some(card) = self.workspace.focused() else {
            return;
        };
        self.report_wait(
            Wait::Save(card),
            TransientNotice::warning(
                Raised::Asked,
                if self.focused_repository_writes_files() {
                    "Wait for the files to be changed, then try again."
                } else {
                    "Wait for the file to finish saving, then try again."
                },
            ),
        );
    }

    /// Whether a completion that moves the window, such as a repository open,
    /// must wait: a dialog owns the window, or the focused repository pane is
    /// saving. Unsaved edits alone don't hold it; the pane's own close and
    /// navigation guards answer for those.
    pub(super) fn navigation_completion_blocked(&self) -> bool {
        self.modal_is_open() || self.focused_repository_is_saving()
    }

    /// Releases what waited in the queue once the check that held it clears,
    /// and on nothing wider: a gate that outlasts its cause would move the
    /// window long after, and after other navigation.
    pub(super) fn release_deferred_navigation_if_unblocked(&mut self) -> Task<Message> {
        let completion_blocked = self.navigation_completion_blocked();
        let covered = self.pull_request_restore_covered();
        // This runs after every update: leave a queue nothing can leave alone.
        if self.deferred_navigation.is_empty() || (completion_blocked && covered) {
            return Task::none();
        }
        let mut ready = Vec::new();
        for message in std::mem::take(&mut self.deferred_navigation) {
            let blocked = match &message {
                Message::RestorePullRequestDialog { .. } => covered,
                // A completion that moves the window, local or a device
                // project entry, waits on this gate, so it is released on it.
                _ => completion_blocked,
            };
            if blocked {
                self.deferred_navigation.push_back(message);
            } else {
                ready.push(cosmic::task::message(message));
            }
        }
        Task::batch(ready)
    }

    pub(super) fn exit_after_language_servers(&mut self) -> Task<Message> {
        if crate::operation_recovery::note_close_blocked_shared(&self.operation_recovery) {
            self.report_wait(
                Wait::FileChange,
                TransientNotice::error(
                    Raised::Asked,
                    "A file change didn't finish. Wait for it, or choose Retry file recovery, before closing this window.",
                ),
            );
            return Task::none();
        }
        self.commit_application_exit(None)
    }

    pub(super) fn request_window_close(&mut self, window: window::Id) -> Task<Message> {
        let _ = crate::operation_recovery::note_close_blocked_shared(&self.operation_recovery);
        self.dialogs.close_save_error = None;
        self.dialogs.awaited_close = None;
        if self.window_close_transient_blocker().is_some()
            || self.unsent_changes_at_close().is_some()
        {
            self.dialogs.automation_close_generation =
                self.dialogs.automation_close_generation.wrapping_add(1);
            self.dialogs.update_losing_changes = None;
            self.dialogs.transient_work_close = Some(window);
            self.dialogs.awaited_close = Some(overlay_stack::AwaitedClose {
                asked: Instant::now(),
                chats: HashSet::new(),
                other: false,
                failed_deletions: overlay_stack::FailedDeletions {
                    worktrees: self.project_ui.failed_deletions().collect(),
                    channels: self.channel_ui.failed_deletions().collect(),
                },
            });
            return dialog_ui::Question::CloseWithUnsavedWork.focus(
                widget::Id::new(TRANSIENT_CLOSE_CANCEL),
                widget::Id::new(TRANSIENT_CLOSE_DISCARD),
            );
        }
        self.dialogs.transient_work_close = None;
        let dirty = self.dirty_window_editors().collect();
        self.begin_dirty_close(DirtyCloseIntent::Application(window), dirty)
    }

    /// Closes the window once the chats its open question waited for have
    /// settled: the person asked for the close and hasn't taken it back. If
    /// one of them failed, or anything else did meanwhile, the question goes
    /// and the window stays, with the failure in sight.
    pub(super) fn finish_awaited_window_close(&mut self) -> Option<Task<Message>> {
        let window = self.dialogs.transient_work_close?;
        let mut awaited = self.dialogs.awaited_close.take()?;
        awaited.chats.extend(self.chat_ui.close_holds());
        awaited.other |= self.unsaved_close_blocker().is_some()
            || self.unsent_changes_at_close().is_some()
            || self.pane_close_blocker(&awaited.chats).is_some();
        if awaited.other
            || awaited.chats.is_empty()
            || self.window_close_transient_blocker().is_some()
            || self.core.main_window_id() != Some(window)
        {
            self.dialogs.awaited_close = Some(awaited);
            return None;
        }
        self.dialogs.transient_work_close = None;
        Some(if self.awaited_close_failed(&awaited) {
            self.window_exit.reopen_on_exit = false;
            Task::batch([
                self.keep_unsent_changes(LeavingBy::Close),
                self.focus_after_closing(ModalLayer::TransientWorkClose),
            ])
        } else {
            self.request_window_close(window)
        })
    }

    /// Whether a chat the close waited for has settled badly, or anything has
    /// failed since the close was asked for.
    fn awaited_close_failed(&self, awaited: &overlay_stack::AwaitedClose) -> bool {
        let holding: HashSet<CardId> = self.chat_ui.close_holds().collect();
        awaited
            .chats
            .difference(&holding)
            .any(|card| self.chat_settled_badly(*card))
            || self
                .status
                .as_ref()
                .is_some_and(|notice| notice.severity == NoticeSeverity::Error)
            || self.notices.recent().any(|entry| {
                entry.notice.severity == NoticeSeverity::Error && entry.raised_at >= awaited.asked
            })
    }

    /// Whether a deletion has failed since the open question about closing the
    /// window was asked.
    pub(super) fn deletion_failed_since_close_was_asked(&self) -> bool {
        self.dialogs.awaited_close.as_ref().is_some_and(|awaited| {
            let before = &awaited.failed_deletions;
            (self.project_ui.failed_deletions()).any(|id| !before.worktrees.contains(&id))
                || (self.channel_ui.failed_deletions()).any(|id| !before.channels.contains(&id))
        })
    }

    /// Whether the window goes, with nothing more to answer, once the chats
    /// its open question waits for have settled well.
    pub(super) fn closes_once_chats_settle(&self) -> bool {
        self.dialogs.awaited_close.as_ref().is_some_and(|awaited| {
            !awaited.other && !awaited.chats.is_empty() && !self.awaited_close_failed(awaited)
        }) && self.session.is_some()
            && self.dirty_window_editors().next().is_none()
    }

    /// Asks whether `update`, which closes this window, may lose changes the
    /// background service hasn't taken. `None` when it loses none.
    pub(super) fn ask_before_update_loses_changes(
        &mut self,
        update: update_ui::Action,
    ) -> Option<Task<Message>> {
        self.unsent_changes_lost_by(LeavingBy::Update)?;
        self.dialogs.automation_close_generation =
            self.dialogs.automation_close_generation.wrapping_add(1);
        self.dialogs.transient_work_close = Some(self.core.main_window_id()?);
        self.dialogs.close_save_error = None;
        self.dialogs.awaited_close = None;
        self.dialogs.update_losing_changes = Some(update);
        Some(dialog_ui::Question::CloseWithUnsavedWork.focus(
            widget::Id::new(TRANSIENT_CLOSE_CANCEL),
            widget::Id::new(TRANSIENT_CLOSE_DISCARD),
        ))
    }

    pub(super) fn dirty_window_editors(&self) -> impl Iterator<Item = CardId> + '_ {
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| card.id)
            .filter(|card| {
                self.cards
                    .get(card)
                    .is_some_and(CardRuntime::blocks_navigation)
            })
    }

    pub(super) fn begin_window_close_save(&mut self, window: window::Id) -> Task<Message> {
        if self.window_exit.window_close_save.is_some() {
            return Task::none();
        }
        if self.core.main_window_id() != Some(window)
            || self.window_exit.exit.is_some()
            || self.window_exit.update_prepared
        {
            self.window_exit.reopen_on_exit = false;
            return Task::none();
        }
        // A retry supersedes the previous failure so an identical second
        // failure changes the status bar's live region and is announced again.
        self.resolve_notice(NoticeKey::WindowCloseSave);
        if self.session.is_none() {
            self.snapshot_workspace_scope();
            let workspace = self.persistent_workspace();
            // A non-strict startup can open an empty window without a writer.
            // The normal snapshot excludes unused startup panes. Everything
            // else must still be kept if it cannot be saved.
            let empty = WorkspaceState {
                id: workspace.id,
                generation: workspace.generation,
                workspace_model_identity: workspace.workspace_model_identity,
                ..WorkspaceState::default()
            };
            if *workspace == empty {
                return self.close_application(None);
            }
            return self.report_window_close_save_error(
                window,
                "cagents can't reach its saved data.".into(),
            );
        }
        let snapshot = self.persist_workspace();
        let (Some(snapshot), Some(writer)) = (snapshot, self.session.as_ref()) else {
            return self.report_window_close_save_error(
                window,
                "cagents can't reach its saved data.".into(),
            );
        };
        let flush = match writer.request_flush() {
            Ok(flush) => flush,
            Err(error) => {
                return self.report_window_close_save_error(window, error);
            }
        };
        let attempt = self.window_exit.next_window_close_attempt();
        self.window_exit.window_close_save = Some(WindowCloseSave {
            window,
            writer: writer.writer_identity(),
            snapshot,
            revision: self.replica_capture.generation,
            ready: false,
        });
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                flush
                    .recv_timeout(Duration::from_secs(20))
                    .map_err(|error| match error {
                        std::sync::mpsc::RecvTimeoutError::Timeout => {
                            "The disk didn't answer in time.".to_owned()
                        }
                        std::sync::mpsc::RecvTimeoutError::Disconnected => {
                            "Saving stopped before it finished.".to_owned()
                        }
                    })?
            })
            .await
            .unwrap_or_else(|error| Err(format!("Saving didn't finish: {error}")));
            Message::WindowCloseSaved { attempt, result }
        })
    }

    /// Asks whether to close `window`, which couldn't be saved, all the same.
    fn report_window_close_save_error(
        &mut self,
        window: window::Id,
        error: String,
    ) -> Task<Message> {
        let next = if self.session.is_some() {
            "Your work is still open. Close the window again to retry."
        } else {
            "Keep this window open to preserve your unsaved work."
        };
        self.report_notice(
            TransientNotice::error(
                Raised::Asked,
                "The window stayed open because its panes and drafts couldn't be saved.",
            )
            .with_details(format!("{error} {next}"))
            .with_key(NoticeKey::WindowCloseSave),
        );
        self.dialogs.transient_work_close = Some(window);
        self.dialogs.update_losing_changes = None;
        self.dialogs.close_save_error = Some(error);
        dialog_ui::Question::CloseWithUnsavedWork.focus(
            widget::Id::new(TRANSIENT_CLOSE_CANCEL),
            widget::Id::new(TRANSIENT_CLOSE_DISCARD),
        )
    }

    pub(super) fn window_close_saved(
        &mut self,
        attempt: u64,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(save) = self.window_exit.window_close_save.as_mut() else {
            return Task::none();
        };
        if self.window_exit.window_close_attempt != attempt {
            return Task::none();
        }
        if self.core.main_window_id() != Some(save.window)
            || !self
                .session
                .as_ref()
                .is_some_and(|writer| writer.owns_writer(&save.writer))
            || self.durable.id != save.snapshot.id
        {
            self.window_exit.window_close_save = None;
            self.window_exit.reopen_on_exit = false;
            return self.keep_unsent_changes(LeavingBy::Close);
        }
        match result {
            Ok(()) => {
                save.ready = true;
                Task::none()
            }
            Err(error) => {
                let window = save.window;
                self.window_exit.window_close_save = None;
                self.report_window_close_save_error(window, error)
            }
        }
    }

    // Run after the update tail, which can settle pane closes, commit drafts
    // and queue newer workspace snapshots.
    pub(super) fn finish_window_close_save(&mut self) -> Task<Message> {
        let Some(save) = self
            .window_exit
            .window_close_save
            .take_if(|save| save.ready)
        else {
            return Task::none();
        };
        if let Some(close) = &self.dialogs.dirty_repository_close {
            self.window_exit.reopen_on_exit = false;
            return if matches!(close.intent, DirtyCloseIntent::Application(_)) {
                Task::none()
            } else {
                self.keep_unsent_changes(LeavingBy::Close)
            };
        }
        if self.window_close_transient_blocker().is_some()
            || self.unsent_changes_at_close().is_some()
            || self.dirty_window_editors().next().is_some()
        {
            return self.request_window_close(save.window);
        }
        // A newer offer could have coalesced the snapshot the writer received.
        // Also capture live work whose deferred autosave hasn't run yet.
        self.snapshot_workspace_scope();
        let current = self.persistent_workspace();
        if save.revision != self.replica_capture.generation || save.snapshot != current {
            return self.begin_window_close_save(save.window);
        }
        self.window_exit.verified_exit_snapshot = Some((save.revision, current));
        self.close_application(None)
    }

    /// Whether this window is already closing or handing off to reopen.
    pub(super) fn is_reopening_window(&self) -> bool {
        self.window_exit.reopen_on_exit
            || self.update_ui.restarting
            || self.window_exit.exit.is_some()
    }

    /// Reopens this window without stopping the background service.
    ///
    /// Closes this window through the normal close flow and spawns the
    /// detached launcher once activations are closed, so the launcher waits
    /// for this process to release its lease and opens a fresh window.
    pub(super) fn reopen_window(&mut self) -> Task<Message> {
        if self.window_exit.reopen_on_exit
            || self.window_exit.exit.is_some()
            || self.window_exit.window_close_save.is_some()
            || self.dialogs.dirty_repository_close.is_some()
            || self.window_exit.update_prepared
            || self.update_ui.restarting
            || self.update_ui.updating()
            || self.modal_is_open()
        {
            return Task::none();
        }
        if self.chrome_ui.open_popup().is_some() {
            self.chrome_ui.close();
        }
        #[cfg(not(test))]
        if let Err(error) = reopen_launcher_path() {
            tracing::warn!(%error, "could not locate the cagents launcher to reopen this window");
            self.status = Some(TransientNotice::failure(
                Raised::Asked,
                "Couldn't reopen this window automatically. Close this window and open cagents again.",
                error,
            ));
            return Task::none();
        }
        self.window_exit.reopen_on_exit = true;
        match self.core.main_window_id() {
            Some(window) => self.request_window_close(window),
            None => {
                self.persist();
                self.close_application(None)
            }
        }
    }

    pub(super) fn commit_application_exit(
        &mut self,
        device_placement: Option<device_ui::SwitchPlacement>,
    ) -> Task<Message> {
        self.window_exit.reopen_on_exit = false;
        if self.window_exit.exit.is_some() {
            return Task::none();
        }
        self.persist();
        self.close_application(device_placement)
    }

    /// Leaves the application: the window first, the process once the window
    /// is gone and the language servers have actually been reaped.
    ///
    /// The window is the only part of the exit anyone sees, so it goes as
    /// soon as any device placement is committed. The reap below, final
    /// session flush in `Drop`, and renderer and runtime teardown take
    /// seconds on a busy machine, and winit destroys a closed toplevel only on
    /// an event-loop pass after the close: an exit that reaches iced first
    /// leaves the window on screen, unresponsive, until the process is gone.
    ///
    /// `shutdown` only *asks*: the processes are stopped by session tasks on
    /// the tokio runtime, and `iced::exit()` takes that runtime away. Waiting
    /// off the update thread and exiting on the answer is what keeps a
    /// `rust-analyzer` - and the proc-macro server it owns - from outliving the
    /// application that spawned it. The wait is bounded by the module's own
    /// reap timeout, so a server that refuses to die cannot hold the exit.
    pub(super) fn close_application(
        &mut self,
        device_placement: Option<device_ui::SwitchPlacement>,
    ) -> Task<Message> {
        self.window_exit.window_close_save = None;
        self.succession.closes();
        self.resolve_notice(NoticeKey::WindowCloseSave);
        if let Err(error) = cagents_ui_transcript::chat_stage::flush() {
            tracing::warn!(target: "cagents::chat_stage", error_code = ?error.raw_os_error(),
                "Could not flush opt-in chat stage measurements");
        }
        // The process outlives its window by the reap and the teardown below.
        // An activation acknowledged in that time would tell `cagents ui` a
        // window is being raised, and it would open none. Refused, the
        // launcher waits for this process to release the window lease and
        // starts a fresh window.
        self.activation_rx.close();
        if std::mem::take(&mut self.window_exit.reopen_on_exit) && device_placement.is_none() {
            #[cfg(test)]
            {
                self.window_exit.reopen_dispatched = true;
            }
            #[cfg(not(test))]
            if let Err(error) = spawn_reopen_window() {
                tracing::warn!(%error, "could not launch cagents to reopen this window");
            }
        }
        self.external_opens.end_fetches();
        let reaped = self.lsp_ui.manager.begin_shutdown();
        let reap = cosmic::task::future(async move {
            reaped.await;
            Message::LanguageServersReaped
        });
        let close = self.close_main_window();
        // The daemon owns provider teardown and the next window reads its
        // receipt. Keep the process for outstanding handoffs and switch changes.
        let chats_closed = !self.chat_ui.close_handoffs_pending();
        let permission_changes_finished = !self.prompt_answering.changes_pending();
        #[cfg(target_os = "macos")]
        macos_window::exit_began();
        self.window_exit.exit_finishing = false;
        self.window_exit.exit = Some(ApplicationExit {
            closing: close.as_ref().map(|(window, _)| *window),
            servers_reaped: false,
            chats_closed,
            permission_changes_finished,
        });
        let daemon_timeout = if chats_closed && permission_changes_finished {
            Task::none()
        } else {
            cosmic::task::future(async move {
                tokio::time::sleep(EXIT_WINDOW_CLOSE_TIMEOUT).await;
                Message::ExitDaemonRequestsTimedOut
            })
        };
        let shutdown = if let Some((window, close)) = close {
            let close_timeout = cosmic::task::future(async move {
                tokio::time::sleep(EXIT_WINDOW_CLOSE_TIMEOUT).await;
                Message::WindowClosed(window)
            });
            Task::batch([close, reap, close_timeout, daemon_timeout])
        } else {
            Task::batch([reap, daemon_timeout])
        };
        if let Some(placement) = device_placement {
            // Update placement off the UI thread before the source disappears
            // and the launcher can be asked to reopen it.
            iced::Task::future(placement.record())
                .discard()
                .chain(shutdown)
        } else {
            shutdown
        }
    }

    /// Records a completed exit step and ends the process once all are done.
    pub(super) fn advance_exit(
        &mut self,
        advance: impl FnOnce(&mut ApplicationExit),
    ) -> Task<Message> {
        let Some(exit) = self.window_exit.exit.as_mut() else {
            return Task::none();
        };
        advance(exit);
        if !exit.is_complete() || self.window_exit.exit_finishing {
            return Task::none();
        }
        self.window_exit.exit_finishing = true;
        // The window's closed report and this exit can land in the very
        // event-loop pass that destroyed the window, and iced would then tear
        // down before winit flushed that destruction to the compositor.
        cosmic::task::future(async {
            tokio::time::sleep(EXIT_FLUSH_GRACE).await;
            Message::FinishApplicationExit
        })
    }

    pub(super) fn finish_application_exit(&mut self) -> Task<Message> {
        if self.window_exit.exit.is_none_or(|exit| !exit.is_complete()) {
            return Task::none();
        }
        #[cfg(target_os = "macos")]
        if macos_window::finish_exit() {
            return Task::none();
        }
        iced::exit()
    }

    /// Whether the main window can close right now without asking a question,
    /// is already closing/exiting, or must ask the person first.
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn quit_readiness(&self) -> macos_termination::QuitReadiness {
        use macos_termination::QuitReadiness;

        if self.window_exit.exit.is_some() {
            return QuitReadiness::ClosingOrExiting;
        }
        if self.window_exit.update_prepared
            || self.dialogs.dirty_repository_close.is_some()
            || self.dialogs.transient_work_close.is_some()
        {
            return QuitReadiness::NeedsQuestion;
        }
        if self.window_exit.window_close_save.is_some() {
            return QuitReadiness::ClosingOrExiting;
        }
        if self.window_close_transient_blocker().is_some()
            || self.has_unsent_changes_at_close()
            || self.dirty_window_editors().next().is_some()
        {
            return QuitReadiness::NeedsQuestion;
        }
        QuitReadiness::CanClose
    }

    /// Routes a macOS `applicationShouldTerminate:` request through the main
    /// window's close flow so saving, confirmation, and cleanup match a close.
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn handle_macos_quit_request(&mut self) -> Task<Message> {
        #[cfg(target_os = "macos")]
        macos_window::quit_dispatched();
        if self.window_exit.update_prepared {
            return Task::none();
        }
        if let Some(window) = self.core.main_window_id() {
            return self.dispatch(Message::WindowCloseRequested(window));
        }
        if self.window_exit.exit.is_some() {
            return Task::none();
        }
        self.commit_application_exit(None)
    }

    /// Closes the main window while the application keeps running, or
    /// `None` when there is no window to close.
    ///
    /// libcosmic answers the main window closing with an immediate
    /// `iced::exit()`, which would take the runtime away from the reap that
    /// [`Self::close_application`] is still waiting on and orphan
    /// every server not yet stopped. With no main window the close is only a
    /// close; [`Application::view_window`] draws the window empty until iced
    /// removes it.
    pub(super) fn close_main_window(&mut self) -> Option<(window::Id, Task<Message>)> {
        let window = self.core.main_window_id()?;
        #[cfg(target_os = "linux")]
        self.release_browser_parent();
        self.core.set_main_window_id(None);
        Some((window, iced::window::close(window)))
    }

    /// Tears down everything that borrows the main window's Wayland surface.
    ///
    /// Exact Wayland parent invariant, which must hold before the parent
    /// window is closed or dropped:
    /// 1. request and join every browser still owned by a card;
    /// 2. join every off-UI-path card-close reaper;
    /// 3. retire the capability generation and explicitly clear every factory
    ///    queue, even when a late UI callback retains its factory Arc;
    /// 4. deactivate/drop the parent lifetime guard.
    ///
    /// Idempotent: the exit path runs it before closing the window, and
    /// `Drop` runs it again for an exit this application did not drive.
    #[cfg(target_os = "linux")]
    pub(super) fn release_browser_parent(&mut self) {
        // Cancel window-owned downloads and drop in-flight reservations before
        // tearing down browser panes so closing cards don't retire into the
        // host during window shutdown (#8120).
        self.browser_downloads_handle.cancel_all();
        self.browser_downloads.clear();
        let cards = self
            .cards
            .iter()
            .filter(|(_, runtime)| matches!(runtime, CardRuntime::Browser(_)))
            .map(|(card, _)| *card)
            .collect::<Vec<_>>();
        let mut browsers = Vec::with_capacity(cards.len());
        for card in cards {
            if let Some(CardRuntime::Browser(browser)) = self.cards.remove(&card) {
                // Every engine is asked before any is awaited, so they tear
                // down together rather than one after another.
                browser.handle.request_shutdown();
                browsers.push(browser);
            }
        }
        for mut browser in browsers {
            browser.handle.shutdown();
        }
        for teardown in self.browser_teardowns.drain(..) {
            let _ = teardown.join();
        }
        // Backstop: cancel any download that arrived between the initial cancel
        // and card shutdown.
        self.browser_downloads_handle.cancel_all();
        self.browser_backend.retire();
        if let Some(factory) = self.browser_factory.take() {
            factory.release_parent();
        }
        if let Some(parent_lifetime) = self.browser_parent_lifetime.take() {
            parent_lifetime.deactivate();
        }
    }

    pub(super) fn activate_main_window(&self, token: Option<String>) -> Task<Message> {
        self.activate_main_window_on_backend(cosmic::app::cosmic::windowing_system(), token)
    }

    pub(super) fn activate_main_window_on_backend(
        &self,
        backend: Option<cosmic::app::cosmic::WindowingSystem>,
        token: Option<String>,
    ) -> Task<Message> {
        self.core
            .main_window_id()
            .map_or_else(Task::none, |window| raise_window(window, backend, token))
    }

    /// What the person wrote outside the panes that is on its way to be saved
    /// or sent. What isn't is saved with the window ([`Self::unsent_text`]),
    /// so it holds no update up, which opens the window again.
    pub(super) fn sending_blocker(&self) -> Option<&'static str> {
        self.automation_ui
            .save_blocker()
            .or_else(|| self.commands.pane.save_blocker())
            .or_else(|| self.candidates_ui.close_blocker())
    }

    /// What was written outside the panes that a window which won't open
    /// again would take with it.
    fn draft_blocker(&self) -> Option<&'static str> {
        self.automation_ui
            .draft_close_blocker()
            .or_else(|| self.commands.pane.draft_close_blocker())
            .or_else(|| self.candidates_ui.close_blocker())
            .or_else(|| self.feedback_close_blocker())
    }

    pub(super) fn window_close_transient_blocker(&self) -> Option<&'static str> {
        self.unsaved_close_blocker()
            .or_else(|| {
                self.chat_ui
                    .holds_window_close()
                    .then_some("Wait for the chat to finish starting or changing views.")
            })
            .or_else(|| self.pane_close_blocker(&HashSet::new()))
    }

    /// What outside the panes a close would lose or cut short.
    fn unsaved_close_blocker(&self) -> Option<&'static str> {
        if self.operation_recovery_pending() {
            return Some(
                "A file change didn't finish. Wait for it, or choose Retry file recovery.",
            );
        }

        if let Some(blocker) = self.draft_blocker() {
            return Some(blocker);
        }
        if self.device_ui.busy() {
            return Some("Wait for the device operation to finish.");
        }
        None
    }

    /// What in a pane a close would lose or cut short, but for a message on
    /// its way from one of the `awaited` chats, which settles by itself.
    fn pane_close_blocker(&self, awaited: &HashSet<CardId>) -> Option<&'static str> {
        self.cards
            .iter()
            .filter(|(card, runtime)| {
                !(awaited.contains(*card)
                    && matches!(runtime, CardRuntime::Chat(chat) if chat.message_on_its_way()))
            })
            .find_map(|(_, runtime)| runtime.restart_blocker())
            .or_else(|| self.parked_chat_restart_blocker())
            .or_else(pull_request_review::issues::restart_blocker)
    }

    pub(super) fn begin_dirty_close(
        &mut self,
        intent: DirtyCloseIntent,
        mut cards: VecDeque<CardId>,
    ) -> Task<Message> {
        let Some(card) = cards.pop_front() else {
            return match intent {
                DirtyCloseIntent::PaneGroup => self.close_pane_group(),
                DirtyCloseIntent::Card(card) => self.dispatch(Message::CloseCard(card)),
                DirtyCloseIntent::Application(window) => self.begin_window_close_save(window),
                DirtyCloseIntent::Channel(channel) => self.resume_channel_deletion(channel),
                DirtyCloseIntent::SelectedChannels => self.resume_sidebar_group_delete(),
                DirtyCloseIntent::ProjectPanes(project) => self.finish_close_project_panes(project),
            };
        };
        self.ask_dirty_close(DirtyRepositoryClose {
            card,
            remaining: cards,
            intent,
        })
    }

    /// Asks about `close.card`, with the keyboard on Cancel unless a dialog
    /// drawn above the question has it.
    fn ask_dirty_close(&mut self, close: DirtyRepositoryClose) -> Task<Message> {
        let cancel = dirty_close_control_id(close.card, DirtyCloseControl::Cancel);
        self.dialogs.dirty_repository_close = Some(close);
        if self.modal_covers(ModalLayer::DirtyRepositoryClose) {
            return Task::none();
        }
        iced::widget::operation::focus(cancel).map(cosmic::Action::App)
    }

    /// Whether the question about an editor's unsaved changes can be drawn:
    /// it is about a file, so it goes when the file's pane does.
    pub(super) fn dirty_close_dialog_visible(&self) -> bool {
        self.dialogs
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| {
                matches!(
                    self.cards.get(&close.card),
                    Some(CardRuntime::Repository(_))
                )
            })
    }

    /// Goes on from a question whose pane has gone, as when another window
    /// closed it once its file was saved elsewhere, so no modal state
    /// outlives the dialog it belonged to: to the next editor with unsaved
    /// changes, or with none left to an end, as Cancel ends it. The person
    /// never answered, so nothing is saved or discarded, and what the
    /// question held back does not go ahead.
    pub(super) fn settle_dirty_close(&mut self) -> Option<Task<Message>> {
        if self.dirty_close_dialog_visible() {
            return None;
        }
        let mut close = self.dialogs.dirty_repository_close.take()?;
        let next = close.next_unresolved(|card| {
            self.cards
                .get(&card)
                .is_some_and(CardRuntime::blocks_navigation)
        });
        Some(match next {
            Some(_) => self.ask_dirty_close(close),
            None => self.end_dirty_close(close.intent),
        })
    }

    /// Lets go of what the question held back, and of the keyboard.
    fn end_dirty_close(&mut self, intent: DirtyCloseIntent) -> Task<Message> {
        match intent {
            DirtyCloseIntent::PaneGroup => self.chrome_ui.closing_group.clear(),
            DirtyCloseIntent::Channel(channel) => self.cancel_channel_deletion(channel),
            DirtyCloseIntent::SelectedChannels => self.sidebar_selection_ui.resolving = None,
            DirtyCloseIntent::Application(_) => {
                self.window_exit.reopen_on_exit = false;
                return Task::batch([
                    self.keep_unsent_changes(LeavingBy::Close),
                    self.focus_after_closing(ModalLayer::DirtyRepositoryClose),
                ]);
            }
            DirtyCloseIntent::Card(_) | DirtyCloseIntent::ProjectPanes(_) => {}
        }
        self.focus_after_closing(ModalLayer::DirtyRepositoryClose)
    }

    pub(super) fn commit_requested_close(&mut self, id: CardId) -> Task<Message> {
        if self
            .card_state(id)
            .is_some_and(|state| matches!(state.kind, CardKind::Chat(_)))
            || self.chat_has_parked_runtime(id)
        {
            return self.begin_chat_close(id);
        }
        if self
            .card_state(id)
            .is_none_or(|card| !card.existence.is_open())
        {
            return Task::none();
        }
        // Only a reservation sends this. A commit for one given up meanwhile,
        // as a stranded one is when a pane waiting behind it is closed again,
        // has nothing left to commit, and starts nothing: the pane stays open.
        if !self
            .workspace
            .pending_close()
            .is_some_and(|pending| pending.unmounting == id)
        {
            self.abandon_removal(id);
            return self.next_queued_card_close();
        }
        if self.pending_terminal_spawn(id) {
            return self.begin_card_close(id);
        }
        if terminal_continuity(self.card_state(id))
            .and_then(TerminalContinuity::live_proof)
            .is_some()
            && !self.terminal_close_state.closed_cards.contains(&id)
        {
            return self.begin_card_close(id);
        }
        match self.commit_card_removal(id, None) {
            Some(task) => task,
            None => {
                // Refused after all: the pane stays, and the closes queued
                // behind it move on.
                self.abandon_removal(id);
                self.next_queued_card_close()
            }
        }
    }

    /// Reports that the pane strip refused `attempt`, in words about the
    /// pane, with the strip's own reason beneath.
    pub(super) fn report_strip_error(
        &mut self,
        attempt: StripAttempt,
        card: Option<CardId>,
        error: &crate::workspace::WorkspaceError,
    ) {
        let pane = card.and_then(|card| self.notice_pane_name(card));
        self.status = Some(attempt.notice(pane.as_deref(), error));
    }

    pub(super) fn report_notice(&mut self, notice: TransientNotice) {
        self.report_notice_under(notice, &crate::daemon_health::current());
    }

    pub(super) fn report_notice_under(
        &mut self,
        notice: TransientNotice,
        health: &crate::daemon_health::State,
    ) {
        if notice.replaced_by(health) {
            // The banner speaks for this outcome now, so an earlier report
            // under the same key would only be giving an outdated reason.
            if let Some(key) = notice.key {
                self.resolve_notice(key);
            }
        } else {
            let details = notice.details.as_deref();
            match notice.severity {
                NoticeSeverity::Error => {
                    tracing::error!(message = %notice.message, details, "application notice")
                }
                NoticeSeverity::Warning => {
                    tracing::warn!(message = %notice.message, details, "application notice")
                }
                NoticeSeverity::Success | NoticeSeverity::News | NoticeSeverity::Progress => {}
            }
            self.notices.record(notice);
        }
    }

    pub(super) fn report_status_notice(&mut self) {
        if let Some(notice) = self.status.take() {
            self.report_notice(notice);
        }
    }

    pub(super) fn close_pane_group(&mut self) -> Task<Message> {
        let cards = std::mem::take(&mut self.chrome_ui.closing_group);
        self.close_tabs(cards)
    }

    pub(super) fn advance_dirty_close(&mut self) -> Task<Message> {
        let Some(mut close) = self.dialogs.dirty_repository_close.take() else {
            return Task::none();
        };
        // Every close resolution is revalidated at this boundary. In
        // particular, discarding an editor buffer cannot clear an unresolved
        // post-persist durability warning, and no stale control message may
        // skip the current repository and reach card teardown or app exit.
        if self
            .cards
            .get(&close.card)
            .is_some_and(CardRuntime::blocks_navigation)
        {
            return self.ask_dirty_close(close);
        }
        let next = close.next_unresolved(|card| {
            self.cards
                .get(&card)
                .is_some_and(CardRuntime::blocks_navigation)
        });
        if next.is_some() {
            return self.ask_dirty_close(close);
        }
        match close.intent {
            DirtyCloseIntent::PaneGroup => self.close_pane_group(),
            // Called rather than sent: a queued pane could start meanwhile and
            // leave this close, the one the reader just asked for, turned away.
            DirtyCloseIntent::Card(card) => self.dispatch(Message::CloseCard(card)),
            DirtyCloseIntent::Application(window) => self.begin_window_close_save(window),
            DirtyCloseIntent::Channel(channel) => self.resume_channel_deletion(channel),
            DirtyCloseIntent::SelectedChannels => self.resume_sidebar_group_delete(),
            DirtyCloseIntent::ProjectPanes(project) => self.finish_close_project_panes(project),
        }
    }

    pub(super) fn cancel_dirty_close(&mut self) -> Task<Message> {
        if self
            .dialogs
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| {
                self.cards
                    .get(&close.card)
                    .is_some_and(CardRuntime::is_saving)
            })
        {
            return Task::none();
        }
        let Some(close) = self.dialogs.dirty_repository_close.take() else {
            return Task::none();
        };
        self.end_dirty_close(close.intent)
    }

    pub(super) fn pull_request_submission_allowed(&self) -> bool {
        self.dialogs.pull_request.as_ref().is_some_and(|dialog| {
            dialog.can_submit() && self.pull_request_refusal(dialog).is_none()
        })
    }

    /// Why nothing can be created from `dialog` now, however complete it is:
    /// its project may no longer be the repository it was opened for, or gh
    /// can't ask GitHub.
    pub(super) fn pull_request_refusal(&self, dialog: &PullRequestDialog) -> Option<String> {
        let project = dialog.project_id;
        let availability = self.repository_load.github_availability.get(&project);
        let repository = match availability {
            // A read that failed says nothing against the repository known
            // before it. The request names that one, and gh answers for
            // whether it can be created there.
            Some(
                GitHubAvailability::Failed { .. }
                | GitHubAvailability::DeviceDisconnected { .. }
                | GitHubAvailability::RateLimited { .. },
            ) => self.repository_load.read_repository(project),
            Some(availability) => availability.repository_key(),
            None => None,
        };
        if repository == Some(&dialog.repository) {
            return None;
        }
        Some(match availability {
            Some(GitHubAvailability::Ready { repository_key, .. }) => format!(
                "This project is now {} on GitHub. Cancel, then open Create pull request again. What you wrote is kept.",
                repository_key.gh_selector()
            ),
            Some(availability) => availability.label().to_owned(),
            None if self.sidebar_model.project(project).is_none() => {
                device_github::PROJECT_CLOSED.to_owned()
            }
            None => self.github_missing(project),
        })
    }

    /// The project whose GitHub the open pull request dialog needs read again
    /// before it can create anything.
    pub(super) fn pull_request_unread_project(&self) -> Option<&SidebarProject> {
        let dialog = self.dialogs.pull_request.as_ref()?;
        self.pull_request_refusal(dialog)?;
        if let Some(GitHubAvailability::Ready { .. } | GitHubAvailability::Loading { .. }) = self
            .repository_load
            .github_availability
            .get(&dialog.project_id)
        {
            return None;
        }
        self.sidebar_model.project(dialog.project_id)
    }

    /// Reads that project again, unless it is being read already.
    pub(super) fn read_pull_request_project(&mut self) -> Task<Message> {
        let Some(id) = self.pull_request_unread_project().map(|project| project.id) else {
            return Task::none();
        };
        let Some(project) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == id && !project.reloading)
        else {
            return Task::none();
        };
        project.reloading = true;
        let repository = project.repository.clone();
        self.repository_load_task(repository, Some(id), false)
    }

    pub(super) fn restore_pull_request_dialog(
        &mut self,
        dialog: Box<PullRequestDialog>,
        generation: u64,
    ) -> Task<Message> {
        if generation != self.dialogs.pull_request_generation || self.dialogs.pull_request.is_some()
        {
            return Task::none();
        }
        if self.palette.is_open() {
            // Use the existing deferred completion queue: the palette stays
            // visible, and a command that opens a modal keeps the draft waiting.
            self.deferred_navigation
                .push_back(Message::RestorePullRequestDialog { dialog, generation });
            return Task::none();
        }
        let covered = self.pull_request_restore_covered();
        let close_chrome = self.update_chrome(chrome_ui::Action::Close);
        self.dialogs.pull_request = Some(*dialog);
        // The branch may have moved, here or on GitHub, since it was read.
        let read = self.read_pull_request_branch();
        if covered {
            return Task::batch([close_chrome, read]);
        }
        let focus =
            iced::widget::operation::focus(pull_request_dialog_focus_id()).map(cosmic::Action::App);
        Task::batch([close_chrome.chain(focus), read])
    }
}

#[cfg(test)]
mod exit_state_tests {
    use super::ExitState;

    #[test]
    fn exit_state_enforces_update_prepare_commit_and_cancel_generations() {
        let mut state = ExitState::default();
        assert_eq!(state.begin_update_commit_flush(), None);

        let gen1 = state.begin_update_prepare();
        assert_eq!(gen1, 1);
        assert!(state.update_prepared);
        assert!(state.update_flush_pending);
        assert!(state.matches_active_update(gen1));
        assert!(state.should_watchdog_update(gen1));
        // Commit is blocked while the initial prepare flush is still pending.
        assert_eq!(state.begin_update_commit_flush(), None);

        state.update_flush_pending = false;
        assert_eq!(state.begin_update_commit_flush(), Some(gen1));
        assert!(state.update_flush_pending);

        // Cancelling invalidates the old generation and clears pending flags.
        state.cancel_update_prepare();
        assert!(!state.update_prepared);
        assert!(!state.update_flush_pending);
        assert!(!state.matches_active_update(gen1));
        assert!(!state.should_watchdog_update(gen1));

        let gen2 = state.begin_update_prepare();
        assert!(gen2 > gen1);
        assert_eq!(state.next_window_close_attempt(), 1);
        assert_eq!(state.next_window_close_attempt(), 2);
    }

    #[test]
    fn window_geometry_validates_resize_scale_and_edge_invariants() {
        let mut geom = super::WindowGeometry::default();
        assert_eq!(geom.size(), cosmic::iced::Size::new(1_600.0, 900.0));
        assert!(!geom.scale_factor_observed);
        assert!(!geom.state_observed);

        assert!(!geom.observe_scale_factor(0.0));
        assert!(!geom.observe_scale_factor(f32::NAN));
        assert!(!geom.scale_factor_observed);
        assert!(geom.observe_scale_factor(2.0));
        assert_eq!(geom.scale_factor, 2.0);
        assert!(geom.scale_factor_observed);

        geom.observe_resize(cosmic::iced::Size::new(-10.0, 1200.0), 1.0);
        assert_eq!(geom.width, 1_600.0);
        assert_eq!(geom.height, 1200.0);
        geom.observe_resize(cosmic::iced::Size::new(2000.0, f32::INFINITY), 1.0);
        assert_eq!(geom.width, 2000.0);
        assert_eq!(geom.height, 1200.0);

        geom.apply_ui_scale_change(1.0, 1.25);
        assert!((geom.width - 1600.0).abs() < 0.01);
        assert!((geom.height - 960.0).abs() < 0.01);

        geom.observe_edge_state(super::WindowFill::default(), true, true);
        assert!(geom.state_observed);
        assert!(!geom.fill.any());
        assert!(geom.right_edge_tiled);
        assert_eq!(geom.edge_inset(1.0), 0.0);
    }

    #[test]
    fn macos_fullscreen_preserves_free_position_and_avoids_menu_bar_origin() {
        use cosmic::iced::{Point, Size};

        let fullscreen = super::WindowFill {
            maximized: false,
            fullscreen: true,
        };

        // Never dragged before entering native full screen: position stays
        // `None` instead of being overwritten with the (0, 0) menu-bar origin.
        let mut geom = super::WindowGeometry {
            size_there: Some(Size::new(1_728.0, 1_117.0)),
            position_there: Some(Point::new(0.0, 0.0)),
            fill: fullscreen,
            fill_answered: true,
            ..super::WindowGeometry::default()
        };
        geom.keep_free_size_with(true);
        assert_eq!(geom.frame().position(), None);
        assert!(geom.position_filled);

        // Leaving full screen before a restored move arrives still keeps `None`.
        geom.fill = super::WindowFill::default();
        geom.keep_free_size_with(true);
        assert_eq!(geom.frame().position(), None);

        // A pre-fullscreen position outside the fullscreen monitor is preserved
        // rather than replaced with (0, 0).
        let saved = Point::new(2_000.0, 120.0);
        let mut moved = super::WindowGeometry {
            size_there: Some(Size::new(1_200.0, 800.0)),
            position_there: Some(saved),
            fill_answered: true,
            ..super::WindowGeometry::default()
        };
        moved.keep_free_size_with(true);
        assert_eq!(moved.frame().position(), Some(saved));

        moved.size_there = Some(Size::new(1_728.0, 1_117.0));
        moved.position_there = Some(Point::new(0.0, 0.0));
        moved.position_filled = false;
        moved.fill = fullscreen;
        moved.keep_free_size_with(true);
        assert_eq!(moved.frame().position(), Some(saved));
        assert!(moved.position_filled);

        // Non-macOS still tracks moving a filled window onto another monitor.
        let mut x11 = super::WindowGeometry {
            size_there: Some(Size::new(1_200.0, 800.0)),
            position_there: Some(Point::new(300.0, 80.0)),
            fill_answered: true,
            ..super::WindowGeometry::default()
        };
        x11.keep_free_size_with(false);
        x11.size_there = Some(Size::new(1_920.0, 1_080.0));
        x11.position_there = Some(Point::new(1_920.0, 0.0));
        x11.position_filled = false;
        x11.fill = fullscreen;
        x11.keep_free_size_with(false);
        assert_eq!(x11.frame().position(), Some(Point::new(1_920.0, 0.0)));
    }
}

#[cfg(test)]
mod strip_attempt_tests {
    use super::*;

    /// A refusal from the pane strip says what didn't happen to the pane,
    /// by name, and why only where the refusal tells the person something;
    /// the strip's own wording, with its card identifiers, stays beneath.
    #[test]
    fn strip_refusals_lead_with_the_pane_not_the_strip() {
        use crate::workspace::WorkspaceError;
        let card = CardId::new();
        for (attempt, pane, error, expected) in [
            (
                StripAttempt::Close,
                Some("“Fix parser”"),
                WorkspaceError::CloseAlreadyPending,
                "Couldn't close “Fix parser”. Another pane is still closing. Try again shortly.",
            ),
            (
                StripAttempt::Focus,
                None,
                WorkspaceError::CardClosing(card),
                "Couldn't move to that pane. It's already closing.",
            ),
            (
                StripAttempt::Resize,
                Some("“Notes”"),
                WorkspaceError::UnknownCard(card),
                "Couldn't resize “Notes”. It's no longer in this window.",
            ),
            (
                StripAttempt::Open,
                None,
                WorkspaceError::DuplicateCard(card),
                "Couldn't open the pane. It's already open in this window.",
            ),
            (
                StripAttempt::Restore,
                None,
                WorkspaceError::FocusInvariant,
                "Couldn't show the pane.",
            ),
            // Nothing the person did started a restore, so there is nothing
            // for them to try again.
            (
                StripAttempt::Restore,
                Some("“Build”"),
                WorkspaceError::CloseAlreadyPending,
                "Couldn't show “Build”. Another pane is still closing.",
            ),
        ] {
            let notice = attempt.notice(pane, &error);
            assert_eq!(notice.severity, NoticeSeverity::Error);
            assert_eq!(notice.message, expected);
            assert_eq!(notice.details, Some(error.to_string()));
        }
    }
}

/// The `cagents` launcher executable to use when reopening this window.
///
/// Inside an installation tree (`<prefix>/versions/<v>/bin/cagents-ui`),
/// prefers `<prefix>/current/bin/cagents` so reopening switches to a newly
/// installed version; otherwise falls back to the CLI beside this executable.
#[cfg(not(test))]
fn reopen_launcher_path() -> Result<PathBuf, String> {
    if let Some(tree) = crate::take_over::own_tree()
        && let Some(versions) = tree.parent()
        && versions.file_name().is_some_and(|name| name == "versions")
        && let Some(prefix) = versions.parent()
        && let Ok(served) = prefix.join("current").canonicalize()
        && served != tree
    {
        let failed = crate::install::Install::at(prefix).is_ok_and(|install| {
            install.state().failed.iter().any(|entry| {
                served
                    .file_name()
                    .is_some_and(|name| name == entry.tree.as_str())
            })
        });
        let current = served.join("bin/cagents");
        if !failed && current.is_file() {
            return Ok(current);
        }
    }
    let launcher = crate::companion::Product::Cli
        .beside_current()
        .map_err(|error| error.to_string())?;
    if !launcher.is_file() {
        return Err(format!(
            "the cagents launcher was not found beside this executable at {}",
            launcher.display()
        ));
    }
    Ok(launcher)
}

#[cfg(not(test))]
fn reopen_launcher_args(device: Option<&str>, slot: &str) -> Vec<String> {
    let origin = device.and_then(|name| {
        crate::device::placement::origin(name, slot)
            .ok()
            .flatten()
            .or_else(|| crate::instance::window_beside(name, slot).ok().flatten())
    });
    reopen_launcher_args_with(device, slot, origin)
}

fn reopen_launcher_args_with(
    device: Option<&str>,
    slot: &str,
    origin: Option<String>,
) -> Vec<String> {
    match device {
        None => vec![
            "--device=local".to_owned(),
            "ui".to_owned(),
            "--window".to_owned(),
            slot.to_owned(),
        ],
        Some(name) => {
            let device_flag = format!("--device={name}");
            if let Some(origin) = origin {
                vec![device_flag, "ui".to_owned(), "--window".to_owned(), origin]
            } else if slot
                == crate::device::scoped_window_slot(name, crate::instance::PRIMARY_WINDOW)
            {
                vec![device_flag, "ui".to_owned()]
            } else {
                vec![device_flag, "ui".to_owned(), "--new-window".to_owned()]
            }
        }
    }
}

#[cfg(not(test))]
fn spawn_reopen_window() -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::process::CommandExt as _;

    let launcher = reopen_launcher_path()?;
    let device = crate::device::selected().map(|device| device.name.as_str());
    let args = reopen_launcher_args(device, crate::instance::window_slot());
    let mut command = crate::descriptor_limit::companion(launcher);
    command
        .args(args)
        .env_remove(crate::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(crate::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .env(crate::instance::UI_LAUNCH_FROM_APP_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    command.spawn().map(drop).map_err(|error| error.to_string())
}

#[cfg(test)]
mod window_move_tests {
    use super::*;
    use iced::futures::{StreamExt, stream};

    #[test]
    fn reopen_launcher_args_preserve_local_and_device_window_slots() {
        assert_eq!(
            reopen_launcher_args_with(None, "primary", None),
            ["--device=local", "ui", "--window", "primary"]
        );
        assert_eq!(
            reopen_launcher_args_with(None, "window-2", None),
            ["--device=local", "ui", "--window", "window-2"]
        );
        let primary_remote =
            crate::device::scoped_window_slot("example-host", crate::instance::PRIMARY_WINDOW);
        assert_eq!(
            reopen_launcher_args_with(Some("example-host"), &primary_remote, None),
            ["--device=example-host", "ui"]
        );
        assert_eq!(
            reopen_launcher_args_with(
                Some("example-host"),
                &primary_remote,
                Some("window-2".to_owned())
            ),
            ["--device=example-host", "ui", "--window", "window-2"]
        );
        let dash_remote =
            crate::device::scoped_window_slot("-desk", crate::instance::PRIMARY_WINDOW);
        assert_eq!(
            reopen_launcher_args_with(Some("-desk"), &dash_remote, None),
            ["--device=-desk", "ui"]
        );
        let fresh_remote = crate::device::fresh_window_slot();
        assert_eq!(
            reopen_launcher_args_with(Some("example-host"), &fresh_remote, None),
            ["--device=example-host", "ui", "--new-window"]
        );
    }

    #[test]
    fn commit_application_exit_clears_reopen_on_exit() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.window_exit.reopen_on_exit = true;
        drop(app.commit_application_exit(None));
        assert!(
            !app.window_exit.reopen_dispatched,
            "external application exits must never spawn a relauncher"
        );
        assert!(!app.window_exit.reopen_on_exit);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_drag_is_reported_once_it_comes_to_rest() {
        // Two drags of a move each frame, a second apart.
        let moves = stream::iter(0..20).then(|step| async move {
            let since_the_last = if step == 10 { 1_000 } else { 16 };
            tokio::time::sleep(Duration::from_millis(since_the_last)).await;
            step
        });
        assert_eq!(settled(moves.boxed()).collect::<Vec<_>>().await, [9, 19]);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_raise_tests {
    use super::*;
    use iced::{
        futures::StreamExt,
        runtime::{Action, window::Action as WindowAction},
    };

    #[test]
    fn raise_window_presents_through_appkit_on_macos() {
        let window = window::Id::RESERVED;
        for task in [
            raise_window::<Message>(window, None, None),
            raise_window_direct::<Message>(window),
        ] {
            let mut stream = iced::runtime::task::into_stream(task).expect("non-empty task");
            let first = iced::futures::executor::block_on(stream.next());
            assert!(matches!(
                first,
                Some(Action::Window(WindowAction::RunWithHandle(id, _))) if id == window
            ));
        }
    }
}
