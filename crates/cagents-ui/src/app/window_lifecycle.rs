//! Window exit, dirty-close dialogs, transient notices, and surface visibility for [`Cagents`].

use super::*;
use cosmic::app::Task;
use cosmic::iced::window;

/// How long a close waits for a save before it says what it waits for.
const CLOSE_SAVE_NOTICE_DELAY: Duration = Duration::from_secs(1);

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
    /// Set once the application has committed to exiting. No later close
    /// request may start the exit again.
    pub(super) exit: Option<ApplicationExit>,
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
    /// Whether the main window is maximized or fullscreen, so the shell offers
    /// no resize border. Tracked here rather than read from `core`, which only
    /// learns it from Wayland window states.
    pub(super) filled: bool,
    /// Whether a Wayland window state has arrived for the main window. Those
    /// events then report maximized and fullscreen, so only a backend without
    /// them, such as X11, needs `query_window_filled` on every resize.
    pub(super) state_observed: bool,
    /// Whether the compositor reports the main window's right edge as tiled,
    /// so the shell offers no resize border there.
    pub(super) right_edge_tiled: bool,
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
            filled: false,
            state_observed: false,
            right_edge_tiled: false,
            controls_points: None,
        }
    }
}

impl WindowGeometry {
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

    pub(super) fn observe_edge_state(&mut self, filled: bool, right_edge_tiled: bool) {
        self.state_observed = true;
        self.filled = filled;
        self.right_edge_tiled = right_edge_tiled;
    }

    pub(super) fn observe_resize(&mut self, size: iced::Size) {
        if size.height.is_finite() && size.height > 0.0 {
            self.height = size.height;
        }
        if size.width.is_finite() && size.width > 0.0 {
            self.width = size.width;
        }
    }

    pub(super) fn apply_ui_scale_change(&mut self, previous_scale: f32, new_scale: f32) {
        let ratio = previous_scale / new_scale;
        self.width *= ratio;
        self.height *= ratio;
    }

    pub(super) fn edge_inset(&self, ui_scale: f32) -> f32 {
        if cfg!(target_os = "macos") || self.filled || self.right_edge_tiled {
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

    pub(super) fn content_width(&self, ui_scale: f32) -> f32 {
        (self.width - self.edge_inset(ui_scale)).max(0.0)
    }
}

impl Cagents {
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
            Wait::Save(card) => {
                self.dialogs
                    .close_saving_first()
                    .is_some_and(|close| close.card == *card)
                    || self.cards.get(card).is_some_and(|runtime| {
                        runtime.is_saving()
                            || matches!(runtime, CardRuntime::Repository(runtime) if runtime.refactor_running())
                    })
            }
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
            Wait::AutomationNotice => self.notification_ui.opening_automation(),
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
        let mut failures = Vec::new();
        for (id, runtime) in &mut self.cards {
            let visible = (workspace_visible && visible_cards.contains(id))
                || self.quick_chat.shown_card() == Some(*id);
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

    /// The focused card when Find is closed in its file and there is a search
    /// for Next and Previous to go on with.
    pub(super) fn focused_repository_card_with_last_find(&self) -> Option<CardId> {
        let card = self.workspace.focused()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        self.file_on_screen(card)?.can_resume_find().then_some(card)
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
    /// as a surface above it.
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
            || self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay)
    }

    /// A pane's overlay takes input from its covered content, while the other
    /// panes and the inspector's own controls remain usable.
    pub(super) fn pane_content_inputs_blocked(&self, card: CardId) -> bool {
        if self.quick_chat.shown_card() == Some(card) {
            return self.inputs_blocked_over_quick_chat();
        }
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
                chat_ui::invalidate_copy_intent();
                iced::clipboard::write(diagnostic.copy_text()).map(cosmic::Action::App)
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
        if self.refuse_while_close_saves() {
            return Task::none();
        }
        // A file autosave is writing now is waited for like one it has still to
        // write. Whatever else holds the window is asked about after that.
        let saving = self.dirty_window_editors().find(|card| {
            matches!(self.cards.get(card),
                Some(CardRuntime::Repository(runtime)) if runtime.saving_all_text())
        });
        if let Some(saving) = saving {
            let mut dirty: VecDeque<_> = self.dirty_window_editors().collect();
            dirty.retain(|card| *card != saving);
            dirty.push_front(saving);
            return self.begin_dirty_close(DirtyCloseIntent::Application(window), dirty);
        }
        let _ = crate::operation_recovery::note_close_blocked_shared(&self.operation_recovery);
        self.dialogs.close_save_error = None;
        if self.window_close_transient_blocker().is_some()
            || self.unsent_changes_at_close().is_some()
        {
            self.dialogs.automation_close_generation =
                self.dialogs.automation_close_generation.wrapping_add(1);
            self.dialogs.update_losing_changes = None;
            self.dialogs.transient_work_close = Some(window);
            return dialog_ui::Question::CloseWithUnsavedWork.focus(
                widget::Id::new(TRANSIENT_CLOSE_CANCEL),
                widget::Id::new(TRANSIENT_CLOSE_DISCARD),
            );
        }
        self.dialogs.transient_work_close = None;
        let dirty = self.dirty_window_editors().collect();
        self.begin_dirty_close(DirtyCloseIntent::Application(window), dirty)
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
        if self.core.main_window_id() != Some(window)
            || self.window_exit.exit.is_some()
            || self.window_exit.window_close_save.is_some()
            || self.window_exit.update_prepared
        {
            return Task::none();
        }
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
            return Task::none();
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
        if self.dialogs.dirty_repository_close.is_some() {
            return Task::none();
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

    pub(super) fn commit_application_exit(
        &mut self,
        device_placement: Option<device_ui::SwitchPlacement>,
    ) -> Task<Message> {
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
        self.resolve_notice(NoticeKey::WindowCloseSave);
        if let Err(error) = crate::performance::chat_stage::flush() {
            tracing::warn!(target: "cagents::chat_stage", error_code = ?error.raw_os_error(),
                "Could not flush opt-in chat stage measurements");
        }
        // The process outlives its window by the reap and the teardown below.
        // An activation acknowledged in that time would tell `cagents ui` a
        // window is being raised, and it would open none. Refused, the
        // launcher waits for this process to release the window lease and
        // starts a fresh window.
        self.activation_rx.close();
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
        if !exit.is_complete() {
            return Task::none();
        }
        // The window's closed report and this exit can land in the very
        // event-loop pass that destroyed the window, and iced would then tear
        // down before winit flushed that destruction to the compositor.
        iced::Task::future(async { tokio::time::sleep(EXIT_FLUSH_GRACE).await })
            .discard()
            .chain(iced::exit())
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
        let Some(window) = self.core.main_window_id() else {
            return Task::none();
        };
        if backend == Some(cosmic::app::cosmic::WindowingSystem::Wayland) {
            // Preserve the compositor's token decision on an actual Wayland
            // surface. Compiling Wayland support does not make an X11 window
            // capable of receiving that platform-specific activation command.
            iced::Task::done(cosmic::Action::Cosmic(cosmic::app::Action::Activate(
                token.unwrap_or_default(),
            )))
        } else {
            iced::window::minimize(window, false)
                .chain(iced::window::gain_focus(window))
                .map(cosmic::Action::App)
        }
    }

    /// What the person wrote that only this window's memory has, which would
    /// go with it however it goes: closed, or restarted by an update. What it
    /// saves ([`Self::unsent_text`]) holds no update up, which opens the
    /// window again.
    pub(super) fn draft_blocker(&self) -> Option<&'static str> {
        self.automation_ui
            .draft_close_blocker()
            .or_else(|| self.commands.pane.draft_close_blocker())
            .or_else(|| self.candidates_ui.close_blocker())
    }

    pub(super) fn window_close_transient_blocker(&self) -> Option<&'static str> {
        if self.operation_recovery_pending() {
            return Some(
                "A file change didn't finish. Wait for it, or choose Retry file recovery.",
            );
        }

        if let Some(blocker) = self
            .draft_blocker()
            .or_else(|| self.feedback_close_blocker())
        {
            return Some(blocker);
        }
        if self.device_ui.dirty() {
            return Some(
                "The device file has unsaved edits. Return to the file to save or discard them.",
            );
        }
        if self.device_ui.busy() {
            return Some("Wait for the device operation to finish.");
        }
        if self.chat_ui.transition_pending() {
            return Some("Wait for the chat to finish starting or changing views.");
        }
        self.cards
            .values()
            .find_map(CardRuntime::restart_blocker)
            .or_else(|| self.parked_chat_restart_blocker())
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
            };
        };
        // Keep a stable workspace fallback even when another modal is
        // currently underneath. That modal may finish its own close animation
        // while dirty-close is topmost; Cancel re-checks the live modal tree
        // and uses this only when none remains.
        let restore_card = self.workspace.focused();
        self.save_or_ask(DirtyRepositoryClose {
            card,
            remaining: cards,
            intent,
            focused: DirtyCloseControl::Cancel,
            restore_card,
            stage: DirtyCloseStage::Asking,
        })
    }

    /// Lets autosave write the text of the editor `close` has come to, where
    /// that is all it needs, and otherwise asks what to do with it. It asks as
    /// well where a close has already waited for this text in vain.
    fn save_or_ask(&mut self, mut close: DirtyRepositoryClose) -> Task<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&close.card) else {
            return self.ask_dirty_close(close);
        };
        let revision = runtime.text_revision();
        if self.dialogs.close_left_unsaved == Some((close.card, revision))
            && !runtime.saving_all_text()
        {
            return self.ask_dirty_close(close);
        }
        let Some(save) = runtime.save_for_close(close.card) else {
            return self.ask_dirty_close(close);
        };
        self.dialogs.close_saves = self.dialogs.close_saves.wrapping_add(1);
        let attempt = self.dialogs.close_saves;
        close.stage = DirtyCloseStage::Saving { revision, attempt };
        self.dialogs.dirty_repository_close = Some(close);
        Task::batch([
            repository_task(save),
            cosmic::task::future(async move {
                tokio::time::sleep(CLOSE_SAVE_NOTICE_DELAY).await;
                Message::CloseSaveSlow(attempt)
            }),
        ])
    }

    /// Opens the question about the editor `close` has come to, on Cancel.
    ///
    /// Only right after the person asked for the close or answered another
    /// question of it. Once the window went on while a save ran, they may be
    /// typing anywhere in it, so the close is given up and they are told.
    fn ask_dirty_close(&mut self, mut close: DirtyRepositoryClose) -> Task<Message> {
        if close.is_saving_first() {
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get(&close.card) {
                self.dialogs.close_left_unsaved = Some((close.card, runtime.text_revision()));
            }
            self.give_up_dirty_close(close.intent, close.card, CloseGivenUp::Unsaved);
            return Task::none();
        }
        close.stage = DirtyCloseStage::Asking;
        close.focused = DirtyCloseControl::Cancel;
        let focus = dirty_close_control_id(close.card, close.focused);
        self.dialogs.dirty_repository_close = Some(close);
        iced::widget::operation::focus(focus).map(cosmic::Action::App)
    }

    /// Goes on with a pending close after something happened in its editor.
    /// `ended` says that a save of it is over, or did not start.
    ///
    /// Nothing closes over text the person typed after asking for the close,
    /// saved or not. Nor are they asked about it: a dialog opening under their
    /// fingers would take the next keys, and those can press Discard.
    pub(super) fn settle_dirty_close(&mut self, ended: bool) -> Task<Message> {
        let Some((card, stage)) = self
            .dialogs
            .dirty_repository_close
            .as_ref()
            .map(|close| (close.card, close.stage))
        else {
            return Task::none();
        };
        match stage {
            DirtyCloseStage::Saving { revision, .. } => {
                let typed_on = match self.cards.get(&card) {
                    Some(CardRuntime::Repository(runtime)) => runtime
                        .text_revision()
                        .is_some_and(|current| Some(current) != revision),
                    _ => false,
                };
                if self.cards.get(&card).is_some_and(CardRuntime::is_saving) || !(ended || typed_on)
                {
                    return Task::none();
                }
                if typed_on {
                    if let Some(close) = self.dialogs.dirty_repository_close.take() {
                        self.give_up_dirty_close(close.intent, card, CloseGivenUp::TypedOn);
                    }
                    return Task::none();
                }
                self.advance_dirty_close()
            }
            DirtyCloseStage::Asking if ended => self.advance_dirty_close(),
            DirtyCloseStage::Asking => Task::none(),
        }
    }

    /// Gives up what `intent` had still to do because of the editor in `card`,
    /// and says so. The keyboard stays where the person types, and the pane
    /// tells why a save failed.
    fn give_up_dirty_close(&mut self, intent: DirtyCloseIntent, card: CardId, why: CloseGivenUp) {
        self.forget_dirty_close(intent);
        let failed = matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
            if runtime.save_error().is_some() || runtime.has_save_conflict());
        let name = self.pane_name(card);
        let (it, named) = match why {
            CloseGivenUp::TypedOn => (
                "you went on typing",
                format!("you went on typing in {name}"),
            ),
            CloseGivenUp::Unsaved if failed => {
                ("it couldn't be saved", format!("{name} couldn't be saved"))
            }
            CloseGivenUp::Unsaved => ("it has unsaved edits", format!("{name} has unsaved edits")),
        };
        let message = match intent {
            DirtyCloseIntent::Card(_) | DirtyCloseIntent::PaneGroup => {
                let subject = self.notice_pane_subject(card);
                format!("{subject} stays open because {it}.")
            }
            DirtyCloseIntent::Application(_) => {
                format!("The window stays open because {named}.")
            }
            DirtyCloseIntent::Channel(_) => format!("The channel was kept because {named}."),
            DirtyCloseIntent::SelectedChannels => {
                format!("The channels were kept because {named}.")
            }
        };
        self.report_notice(TransientNotice::warning(Raised::Asked, message));
    }

    /// Says what is held up once a save takes long enough to wonder about, or
    /// gives the close up if the save never began.
    pub(super) fn close_save_slow(&mut self, attempt: u64) -> Task<Message> {
        let Some((card, intent)) = self
            .dialogs
            .dirty_repository_close
            .as_ref()
            .filter(|close| {
                matches!(close.stage, DirtyCloseStage::Saving { attempt: waiting, .. }
                    if waiting == attempt)
            })
            .map(|close| (close.card, close.intent))
        else {
            return Task::none();
        };
        if !self.cards.get(&card).is_some_and(CardRuntime::is_saving) {
            return self.settle_dirty_close(true);
        }
        self.report_close_saves(card, intent);
        Task::none()
    }

    /// Says what happens once `card` has been saved.
    fn report_close_saves(&mut self, card: CardId, intent: DirtyCloseIntent) {
        let name = self.pane_name(card);
        let message = match intent {
            DirtyCloseIntent::Card(_) | DirtyCloseIntent::PaneGroup => {
                format!("{name} closes once it has been saved.")
            }
            DirtyCloseIntent::Application(_) => {
                format!("The window closes once {name} has been saved.")
            }
            DirtyCloseIntent::Channel(_) => {
                format!("The channel is deleted once {name} has been saved.")
            }
            DirtyCloseIntent::SelectedChannels => {
                format!("The channels are deleted once {name} has been saved.")
            }
        };
        self.report_wait(
            Wait::Save(card),
            TransientNotice::new(Raised::Asked, NoticeSeverity::Progress, message),
        );
    }

    /// Turns away something that needs the pending close out of the way while
    /// that waits for a save, and says so. While the window waits to close,
    /// each further try says what it waits for, even once put away.
    pub(super) fn refuse_while_close_saves(&mut self) -> bool {
        let Some((card, intent)) = self
            .dialogs
            .close_saving_first()
            .map(|close| (close.card, close.intent))
        else {
            return false;
        };
        if matches!(intent, DirtyCloseIntent::Application(_)) {
            self.resolve_notice(NoticeKey::Wait(Wait::Save(card)));
            self.report_close_saves(card, intent);
        } else {
            let name = self.pane_name(card);
            self.report_wait(
                Wait::Save(card),
                TransientNotice::warning(
                    Raised::Asked,
                    format!("Wait for {name} to finish saving, then try again."),
                ),
            );
        }
        true
    }

    /// Drops what `intent` had still to do.
    fn forget_dirty_close(&mut self, intent: DirtyCloseIntent) {
        match intent {
            DirtyCloseIntent::PaneGroup => self.chrome_ui.closing_group.clear(),
            DirtyCloseIntent::Channel(channel) => self.cancel_channel_deletion(channel),
            DirtyCloseIntent::SelectedChannels => self.sidebar_selection_ui.resolving = None,
            DirtyCloseIntent::Card(_) | DirtyCloseIntent::Application(_) => {}
        }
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
        // Typed in between the close and its commit: the text is settled
        // first, like any other the close would lose.
        if self
            .cards
            .get(&id)
            .is_some_and(CardRuntime::blocks_navigation)
        {
            self.abandon_removal(id);
            return self.dispatch(Message::CloseCard(id));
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
                NoticeSeverity::Success | NoticeSeverity::Progress => {}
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
        let unresolved = |card: CardId| {
            self.cards
                .get(&card)
                .is_some_and(CardRuntime::blocks_navigation)
        };
        if close.next_unresolved(unresolved).is_some() {
            return self.save_or_ask(close);
        }
        // A pane of the group that had nothing unsaved when the group was
        // closed may have now, if the window went on while a save ran. The
        // person is typing there, so it isn't asked about either.
        if close.intent == DirtyCloseIntent::PaneGroup
            && let Some(card) = self
                .chrome_ui
                .closing_group
                .iter()
                .copied()
                .find(|card| unresolved(*card))
        {
            if close.is_saving_first() {
                self.give_up_dirty_close(close.intent, card, CloseGivenUp::TypedOn);
                return Task::none();
            }
            close.card = card;
            return self.save_or_ask(close);
        }
        match close.intent {
            DirtyCloseIntent::PaneGroup => self.close_pane_group(),
            // Called rather than sent: a queued pane could start meanwhile and
            // leave this close, the one the reader just asked for, turned away.
            DirtyCloseIntent::Card(card) => self.dispatch(Message::CloseCard(card)),
            DirtyCloseIntent::Application(window) => self.begin_window_close_save(window),
            DirtyCloseIntent::Channel(channel) => self.resume_channel_deletion(channel),
            DirtyCloseIntent::SelectedChannels => self.resume_sidebar_group_delete(),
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
        self.forget_dirty_close(close.intent);
        let restore_focus = self.nested_modal_focus_target().unwrap_or_else(|| {
            resolve_restore_card(close.restore_card, self.workspace.focused(), |card| {
                self.workspace.order().any(|candidate| candidate == card)
            })
            .map(|card| self.card_keyboard_focus(card))
            .unwrap_or_else(|| widget::Id::new(TOOLBAR_FOCUS_ID))
        });
        iced::widget::operation::focus(restore_focus).map(cosmic::Action::App)
    }

    pub(super) fn pull_request_submission_allowed(&self) -> bool {
        self.dialogs.pull_request.as_ref().is_some_and(|dialog| {
            dialog.can_submit()
                && self
                    .repository_load
                    .github_availability
                    .get(&dialog.project_id)
                    .and_then(GitHubAvailability::repository_key)
                    == Some(&dialog.repository)
        })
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
        if covered {
            return close_chrome;
        }
        close_chrome.chain(
            iced::widget::operation::focus(pull_request_dialog_focus_id()).map(cosmic::Action::App),
        )
    }

    pub(super) fn cycle_dirty_close_focus(&mut self, backwards: bool) -> Task<Message> {
        let Some(close) = self.dialogs.dirty_repository_close.as_mut() else {
            return Task::none();
        };
        let saving = self
            .cards
            .get(&close.card)
            .is_some_and(CardRuntime::is_saving);
        if saving {
            return Task::none();
        }
        let discardable = self
            .cards
            .get(&close.card)
            .is_some_and(CardRuntime::can_abandon_unsaved_changes);
        close.focused = next_dirty_close_control(close.focused, backwards, saving, discardable);
        iced::widget::operation::focus(dirty_close_control_id(close.card, close.focused))
            .map(cosmic::Action::App)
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

        geom.observe_resize(cosmic::iced::Size::new(-10.0, 1200.0));
        assert_eq!(geom.width, 1_600.0);
        assert_eq!(geom.height, 1200.0);
        geom.observe_resize(cosmic::iced::Size::new(2000.0, f32::INFINITY));
        assert_eq!(geom.width, 2000.0);
        assert_eq!(geom.height, 1200.0);

        geom.apply_ui_scale_change(1.0, 1.25);
        assert!((geom.width - 1600.0).abs() < 0.01);
        assert!((geom.height - 960.0).abs() < 0.01);

        geom.observe_edge_state(false, true);
        assert!(geom.state_observed);
        assert!(!geom.filled);
        assert!(geom.right_edge_tiled);
        assert_eq!(geom.edge_inset(1.0), 0.0);
        assert_eq!(geom.content_width(1.0), geom.width);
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
